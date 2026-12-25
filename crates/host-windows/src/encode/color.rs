use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::error::HostError;

const POOL_WORKERS: usize = 3;

#[derive(Clone, Copy)]
enum BandKind {
    Unscaled {
        min_stride: usize,
    },
    Scaled {
        src_h: usize,
        dst_h: usize,
        x_map_ptr: usize,
        x_map_len: usize,
    },
}

#[derive(Clone, Copy)]
struct BandJob {
    kind: BandKind,
    bgra_ptr: usize,
    bgra_len: usize,
    width: usize,
    stride: usize,
    start_pair: usize,
    band_pairs: usize,
    y_ptr: usize,
    y_len: usize,
    uv_ptr: usize,
    uv_len: usize,
}

struct WorkerSlot {
    job: Mutex<Option<BandJob>>,
    cvar: Condvar,
}

struct CompletionState {
    remaining: Mutex<usize>,
    cvar: Condvar,
}

struct CachedXMap {
    src_w: usize,
    dst_w: usize,
    map: Vec<(usize, usize)>,
}

struct ColorPool {
    workers: Vec<Arc<WorkerSlot>>,
    completion: Arc<CompletionState>,
    cached_x_map: Option<CachedXMap>,
}

struct CompletionWaitGuard<'a> {
    completion: &'a CompletionState,
    active: bool,
}

impl Drop for CompletionWaitGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut rem = match self.completion.remaining.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        while *rem > 0 {
            rem = match self.completion.cvar.wait(rem) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        self.active = false;
    }
}

impl ColorPool {
    fn new() -> Self {
        let completion = Arc::new(CompletionState {
            remaining: Mutex::new(0),
            cvar: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(POOL_WORKERS);
        for idx in 0..POOL_WORKERS {
            let slot = Arc::new(WorkerSlot {
                job: Mutex::new(None),
                cvar: Condvar::new(),
            });
            let slot_w = Arc::clone(&slot);
            let comp_w = Arc::clone(&completion);
            if std::thread::Builder::new()
                .name(format!("relay-nv12-{idx}"))
                .spawn(move || loop {
                    let job = {
                        let mut g = slot_w.job.lock().unwrap();
                        while g.is_none() {
                            g = slot_w.cvar.wait(g).unwrap();
                        }
                        g.take().unwrap()
                    };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        unsafe { execute_band_job(job) };
                    }));
                    let mut rem = comp_w.remaining.lock().unwrap();
                    *rem -= 1;
                    if *rem == 0 {
                        comp_w.cvar.notify_one();
                    }
                })
                .is_ok()
            {
                workers.push(slot);
            }
        }
        Self {
            workers,
            completion,
            cached_x_map: None,
        }
    }

    fn x_map_for(&mut self, src_w: usize, dst_w: usize) -> &[(usize, usize)] {
        let needs_rebuild = !matches!(
            self.cached_x_map,
            Some(ref c) if c.src_w == src_w && c.dst_w == dst_w
        );
        if needs_rebuild {
            let mut map = Vec::with_capacity(dst_w);
            for dx in 0..dst_w {
                let sx0 = (dx * src_w) / dst_w;
                let sx1 = (sx0 + 1).min(src_w - 1);
                map.push((sx0 * 4, sx1 * 4));
            }
            self.cached_x_map = Some(CachedXMap { src_w, dst_w, map });
        }
        &self.cached_x_map.as_ref().unwrap().map
    }

    fn dispatch_bands(&self, jobs: &[BandJob]) {
        if jobs.is_empty() {
            return;
        }
        let worker_count = (jobs.len() - 1).min(self.workers.len());
        if worker_count == 0 {
            for &job in jobs {
                unsafe {
                    execute_band_job(job);
                }
            }
            return;
        }

        *self.completion.remaining.lock().unwrap() = worker_count;
        let _wait_guard = CompletionWaitGuard {
            completion: &self.completion,
            active: true,
        };
        for i in 0..worker_count {
            let slot = &self.workers[i];
            *slot.job.lock().unwrap() = Some(jobs[i + 1]);
            slot.cvar.notify_one();
        }
        unsafe {
            execute_band_job(jobs[0]);
            for &extra in &jobs[1 + worker_count..] {
                execute_band_job(extra);
            }
        }
    }
}

fn color_pool() -> &'static Mutex<ColorPool> {
    static POOL: OnceLock<Mutex<ColorPool>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(ColorPool::new()))
}

unsafe fn execute_band_job(job: BandJob) {
    let bgra = std::slice::from_raw_parts(job.bgra_ptr as *const u8, job.bgra_len);
    let y_chunk = std::slice::from_raw_parts_mut(job.y_ptr as *mut u8, job.y_len);
    let uv_chunk = std::slice::from_raw_parts_mut(job.uv_ptr as *mut u8, job.uv_len);
    match job.kind {
        BandKind::Unscaled { min_stride } => {
            convert_bgra_band(
                bgra,
                job.width,
                job.stride,
                min_stride,
                job.start_pair,
                job.band_pairs,
                y_chunk,
                uv_chunk,
            );
        }
        BandKind::Scaled {
            src_h,
            dst_h,
            x_map_ptr,
            x_map_len,
        } => {
            let x_map = std::slice::from_raw_parts(x_map_ptr as *const (usize, usize), x_map_len);
            convert_bgra_scaled_band(
                bgra,
                src_h,
                job.stride,
                job.width,
                dst_h,
                x_map,
                job.start_pair,
                job.band_pairs,
                y_chunk,
                uv_chunk,
            );
        }
    }
}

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

    // Parallelize across 4 bands (caller + 3 persistent workers) for HD/1600p/4K frames.
    let total_pairs = height / 2;
    let num_bands = if total_pairs >= 128 { 4 } else { 1 };
    if num_bands == 1 {
        convert_bgra_band(bgra, width, stride, min_stride, 0, total_pairs, y_plane, uv_plane);
    } else {
        let pairs_per_band = total_pairs.div_ceil(num_bands);
        let mut jobs = Vec::with_capacity(num_bands);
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
            jobs.push(BandJob {
                kind: BandKind::Unscaled { min_stride },
                bgra_ptr: bgra.as_ptr() as usize,
                bgra_len: bgra.len(),
                width,
                stride,
                start_pair,
                band_pairs,
                y_ptr: y_chunk.as_mut_ptr() as usize,
                y_len: y_chunk.len(),
                uv_ptr: uv_chunk.as_mut_ptr() as usize,
                uv_len: uv_chunk.len(),
            });
        }
        let pool = color_pool().lock().unwrap();
        pool.dispatch_bands(&jobs);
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
/// limited-range NV12 across 4 parallel CPU threads (caller + persistent 3-worker pool) with
/// cached `x_map` and zero per-frame thread spawn or intermediate BGRA buffer allocation.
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

    let mut pool = color_pool().lock().unwrap();
    let total_pairs = dst_h / 2;
    let num_bands = if total_pairs >= 64 { 4 } else { 1 };
    if num_bands == 1 {
        let x_map = pool.x_map_for(src_w, dst_w);
        convert_bgra_scaled_band(
            bgra,
            src_h,
            src_stride,
            dst_w,
            dst_h,
            x_map,
            0,
            total_pairs,
            y_plane,
            uv_plane,
        );
    } else {
        let (x_map_ptr, x_map_len) = {
            let xm = pool.x_map_for(src_w, dst_w);
            (xm.as_ptr() as usize, xm.len())
        };
        let pairs_per_band = total_pairs.div_ceil(num_bands);
        let mut jobs = Vec::with_capacity(num_bands);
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
            jobs.push(BandJob {
                kind: BandKind::Scaled {
                    src_h,
                    dst_h,
                    x_map_ptr,
                    x_map_len,
                },
                bgra_ptr: bgra.as_ptr() as usize,
                bgra_len: bgra.len(),
                width: dst_w,
                stride: src_stride,
                start_pair,
                band_pairs,
                y_ptr: y_chunk.as_mut_ptr() as usize,
                y_len: y_chunk.len(),
                uv_ptr: uv_chunk.as_mut_ptr() as usize,
                uv_len: uv_chunk.len(),
            });
        }
        pool.dispatch_bands(&jobs);
    }

    Ok(())
}

#[inline(always)]
fn avg2x2_bgra(r0: &[u8], r1: &[u8], oa: usize, ob: usize) -> (u8, u8, u8) {
    let b = ((r0[oa] as u16 + r0[ob] as u16 + r1[oa] as u16 + r1[ob] as u16 + 2) >> 2) as u8;
    let g = ((r0[oa + 1] as u16 + r0[ob + 1] as u16 + r1[oa + 1] as u16 + r1[ob + 1] as u16 + 2)
        >> 2) as u8;
    let r = ((r0[oa + 2] as u16 + r0[ob + 2] as u16 + r1[oa + 2] as u16 + r1[ob + 2] as u16 + 2)
        >> 2) as u8;
    (r, g, b)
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
        let sy0b = (sy0 + 1).min(src_h - 1);
        let sy1 = ((dy1 * src_h) / dst_h).min(src_h - 1);
        let sy1b = (sy1 + 1).min(src_h - 1);
        let src0a = &bgra[sy0 * src_stride..sy0 * src_stride + src_stride];
        let src0b = &bgra[sy0b * src_stride..sy0b * src_stride + src_stride];
        let src1a = &bgra[sy1 * src_stride..sy1 * src_stride + src_stride];
        let src1b = &bgra[sy1b * src_stride..sy1b * src_stride + src_stride];

        let (dst_y0, dst_y1) = y_chunk[local_pair * 2 * dst_w..(local_pair + 1) * 2 * dst_w]
            .split_at_mut(dst_w);
        let dst_uv = &mut uv_chunk[local_pair * dst_w..(local_pair + 1) * dst_w];

        for col_pair in 0..(dst_w / 2) {
            let x0 = col_pair * 2;
            let x1 = x0 + 1;
            let (ox0a, ox0b) = x_map[x0];
            let (ox1a, ox1b) = x_map[x1];

            // 2x2 box average per destination pixel reduces both horizontal and vertical aliasing
            // on thin desktop text during CPU fallback downscaling.
            let (r00, g00, b00) = avg2x2_bgra(src0a, src0b, ox0a, ox0b);
            let (r01, g01, b01) = avg2x2_bgra(src0a, src0b, ox1a, ox1b);
            let (r10, g10, b10) = avg2x2_bgra(src1a, src1b, ox0a, ox0b);
            let (r11, g11, b11) = avg2x2_bgra(src1a, src1b, ox1a, ox1b);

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

    #[test]
    fn persistent_pool_nv12_matches_single_threaded_bit_for_bit_across_resolutions() {
        fn make_pattern(w: usize, h: usize, stride: usize, seed: u8) -> Vec<u8> {
            let mut bgra = vec![0xAAu8; stride * h];
            for y in 0..h {
                for x in 0..w {
                    let i = y * stride + x * 4;
                    bgra[i] = ((x * 7 + y * 3 + seed as usize) & 0xFF) as u8;
                    bgra[i + 1] = ((x * 3 + y * 11 + seed as usize) & 0xFF) as u8;
                    bgra[i + 2] = ((x * 13 + y * 5 + seed as usize) & 0xFF) as u8;
                    bgra[i + 3] = 255;
                }
            }
            bgra
        }

        // Unscaled parallel path (height >= 256 -> total_pairs >= 128), non-divisible-by-4 pairs + padded stride
        for &(w, h, seed) in &[(320usize, 258usize, 1u8), (640, 360, 2), (512, 260, 3)] {
            let stride = w * 4 + 16;
            let bgra = make_pattern(w, h, stride, seed);
            let mut got = Vec::new();
            bgra_to_nv12(&bgra, w, h, stride, &mut got).unwrap();

            let y_len = w * h;
            let mut expected = vec![0u8; y_len + y_len / 2];
            let (ey, euv) = expected.split_at_mut(y_len);
            convert_bgra_band(&bgra, w, stride, w * 4, 0, h / 2, ey, euv);
            assert_eq!(got, expected, "unscaled mismatch at {w}x{h}");
        }

        // Scaled parallel path (dst_h >= 128 -> total_pairs >= 64) across multiple resolutions & cached x_map switches
        for &(sw, sh, dw, dh, seed) in &[
            (1920usize, 1080usize, 960usize, 540usize, 4u8),
            (1280, 800, 640, 400, 5),
            (1920, 1080, 960, 540, 6), // repeat dims to exercise cached x_map reuse
            (800, 600, 400, 262, 7),   // odd pair count 131
        ] {
            let stride = sw * 4 + 8;
            let bgra = make_pattern(sw, sh, stride, seed);
            let mut got = Vec::new();
            bgra_to_nv12_scaled(&bgra, sw, sh, stride, dw, dh, &mut got).unwrap();

            let mut x_map = Vec::with_capacity(dw);
            for dx in 0..dw {
                let sx0 = (dx * sw) / dw;
                let sx1 = (sx0 + 1).min(sw - 1);
                x_map.push((sx0 * 4, sx1 * 4));
            }
            let y_len = dw * dh;
            let mut expected = vec![0u8; y_len + y_len / 2];
            let (ey, euv) = expected.split_at_mut(y_len);
            convert_bgra_scaled_band(&bgra, sh, stride, dw, dh, &x_map, 0, dh / 2, ey, euv);
            assert_eq!(got, expected, "scaled mismatch at {sw}x{sh}->{dw}x{dh}");
        }
    }

    #[test]
    fn scaled_nv12_preserves_thin_horizontal_line_via_vertical_average() {
        // White 8x8 frame with a 1px black line on odd row y=1 (skipped by point sampling sy0=0).
        let (sw, sh, dw, dh) = (8usize, 8usize, 4usize, 4usize);
        let stride = sw * 4;
        let mut bgra = vec![255u8; stride * sh];
        for x in 0..sw {
            let off = stride + x * 4;
            bgra[off] = 0;
            bgra[off + 1] = 0;
            bgra[off + 2] = 0;
        }
        let mut out = Vec::new();
        bgra_to_nv12_scaled(&bgra, sw, sh, stride, dw, dh, &mut out).unwrap();
        // Destination row 0 blends source rows 0 (white=255) and 1 (black=0) -> gray (~128 -> Y<180).
        assert!(out[0] < 180, "expected vertical average to retain row 1 line, got Y={}", out[0]);
    }
}
