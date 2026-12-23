use std::time::{SystemTime, UNIX_EPOCH};

use crate::capture::{CaptureBounds, CapturedFrame, ScreenCapturer};
use crate::error::HostError;
use crate::pipeline::hash_frame_bytes;

/// Animated SMPTE/RGB color-bar capturer with moving sweep bar, monotonic frame counter,
/// and timestamp overlay. Supports static-frame mode for deterministic pipeline testing.
pub struct MockCapturer {
    width: u16,
    height: u16,
    fps: u8,
    seq: u64,
    static_mode: bool,
    timeout_after_first: bool,
    emitted_once: bool,
    bounds: CaptureBounds,
    monitor_tag: u32,
    last_hash: Option<u64>,
    pixel_override: Option<[u8; 4]>,
    last_timestamp_us: u64,
}

/// 8 vivid SMPTE-inspired BGRA colors (B, G, R, A).
const BARS_BGRA: [[u8; 4]; 8] = [
    [235, 235, 235, 255], // White
    [16, 235, 235, 255],  // Yellow
    [235, 235, 16, 255],  // Cyan
    [16, 235, 16, 255],   // Green
    [235, 16, 235, 255],  // Magenta
    [16, 16, 235, 255],   // Red
    [235, 16, 16, 255],   // Blue
    [16, 16, 16, 255],    // Dark Gray
];

impl MockCapturer {
    pub fn new(width: u16, height: u16, fps: u8) -> Result<Self, HostError> {
        validate_mock_params(width, height, fps)?;
        Ok(Self {
            width,
            height,
            fps,
            seq: 0,
            static_mode: false,
            timeout_after_first: false,
            emitted_once: false,
            bounds: CaptureBounds::from_dimensions(width, height),
            monitor_tag: 0,
            last_hash: None,
            pixel_override: None,
            last_timestamp_us: 0,
        })
    }

    pub fn set_static_mode(&mut self, static_mode: bool) {
        self.static_mode = static_mode;
    }

    pub fn set_timeout_after_first(&mut self, enabled: bool) {
        self.timeout_after_first = enabled;
    }

    pub fn set_capture_bounds(&mut self, bounds: CaptureBounds) {
        self.bounds = bounds;
    }

    pub fn set_monitor_tag(&mut self, tag: u32) {
        self.monitor_tag = tag;
        self.last_hash = None;
    }

    pub fn set_pixel_override(&mut self, bgra: Option<[u8; 4]>) {
        self.pixel_override = bgra;
    }

    pub fn capture_at_timestamp(&mut self, timestamp_us: u64) -> Result<CapturedFrame, HostError> {
        self.seq += 1;
        let ts = if timestamp_us > self.last_timestamp_us {
            timestamp_us
        } else {
            self.last_timestamp_us + (1_000_000 / self.fps as u64).max(1)
        };
        self.last_timestamp_us = ts;

        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        let mut bgra = vec![0u8; stride * h];

        let anim_seq = if self.static_mode { 0 } else { self.seq };

        for y in 0..h {
            let row = &mut bgra[y * stride..(y + 1) * stride];
            for x in 0..w {
                let bar_idx = (x * BARS_BGRA.len()) / w;
                let color = BARS_BGRA[bar_idx.min(BARS_BGRA.len() - 1)];
                let off = x * 4;
                row[off..off + 4].copy_from_slice(&color);
            }
        }

        if !self.static_mode {
            // Moving vertical sweep bar + counter strip in the lower band so motion is visually unmistakable
            let sweep_w = (w / 16).max(8);
            let sweep_x = ((anim_seq as usize * 12) % w.max(1)).min(w.saturating_sub(1));
            let y_start = (h * 3) / 4;
            let y_end = ((h * 7) / 8).min(h);
            for y in y_start..y_end {
                for dx in 0..sweep_w {
                    let px = (sweep_x + dx) % w;
                    let off = y * stride + px * 4;
                    bgra[off..off + 4].copy_from_slice(&[255, 128, 16, 255]);
                }
            }
            // Binary frame counter & timestamp indicator blocks in top-left box
            let box_w = w.min(256);
            let box_h = h.min(24);
            for y in 0..box_h {
                for x in 0..box_w {
                    let off = y * stride + x * 4;
                    bgra[off..off + 4].copy_from_slice(&[24, 24, 24, 255]);
                }
            }
            for bit in 0..32usize {
                let bx = 8 + bit * 6;
                if bx + 4 >= box_w {
                    break;
                }
                let set = ((self.seq >> bit) & 1) == 1;
                let col = if set {
                    [64, 255, 64, 255]
                } else {
                    [60, 60, 60, 255]
                };
                for y in 4..box_h.min(12) {
                    for x in bx..bx + 4 {
                        let off = y * stride + x * 4;
                        bgra[off..off + 4].copy_from_slice(&col);
                    }
                }
            }
            for bit in 0..32usize {
                let bx = 8 + bit * 6;
                if bx + 4 >= box_w {
                    break;
                }
                let set = (((ts / 1000) >> bit) & 1) == 1;
                let col = if set {
                    [255, 220, 64, 255]
                } else {
                    [50, 50, 50, 255]
                };
                for y in 14..box_h.min(20) {
                    for x in bx..bx + 4 {
                        let off = y * stride + x * 4;
                        bgra[off..off + 4].copy_from_slice(&col);
                    }
                }
            }
        }

        if self.monitor_tag > 0 {
            let tint = ((self.monitor_tag.wrapping_mul(67)) & 0xFF) as u8;
            let bar_h = h.min(16);
            for y in 0..bar_h {
                for x in 0..w.min(64) {
                    let off = y * stride + x * 4;
                    bgra[off..off + 4].copy_from_slice(&[tint, 255u8.saturating_sub(tint), 220, 255]);
                }
            }
        }

        if let Some(px) = self.pixel_override {
            bgra[0..4].copy_from_slice(&px);
        }

        let frame_hash = hash_frame_bytes(&bgra);
        let dirty = self.last_hash != Some(frame_hash);
        self.last_hash = Some(frame_hash);

        let frame = CapturedFrame {
            seq: self.seq,
            timestamp_us: ts,
            width: self.width,
            height: self.height,
            stride,
            bgra: std::sync::Arc::new(bgra),
            #[cfg(windows)]
            gpu_surface: None,
            dirty,
            frame_hash,
            is_dual_atlas: false,
        };
        frame.validate()?;
        Ok(frame)
    }
}

fn validate_mock_params(width: u16, height: u16, fps: u8) -> Result<(), HostError> {
    if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(HostError::Capture(format!(
            "MockCapturer dimensions {width}x{height} must be even and >= 2"
        )));
    }
    if fps == 0 {
        return Err(HostError::Capture("MockCapturer fps must be > 0".into()));
    }
    Ok(())
}

impl ScreenCapturer for MockCapturer {
    fn name(&self) -> &'static str {
        "MockCapturer"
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
        if self.timeout_after_first && self.emitted_once {
            return Ok(None);
        }
        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        let frame = self.capture_at_timestamp(now_us)?;
        self.emitted_once = true;
        Ok(Some(frame))
    }

    fn set_target_mode(&mut self, width: u16, height: u16, fps: u8) -> Result<(), HostError> {
        let w = if width == 0 { self.width } else { width & !1 };
        let h = if height == 0 { self.height } else { height & !1 };
        let f = if fps == 0 { self.fps } else { fps };
        validate_mock_params(w, h, f)?;
        self.width = w;
        self.height = h;
        self.fps = f;
        self.bounds.width = w as i32;
        self.bounds.height = h as i32;
        self.last_hash = None;
        self.emitted_once = false;
        Ok(())
    }

    fn set_static_mode(&mut self, static_mode: bool) {
        self.static_mode = static_mode;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn mock_capturer_produces_distinct_color_bars_and_animated_motion() {
        let mut cap = MockCapturer::new(640, 360, 30).unwrap();
        let f1 = cap.capture_at_timestamp(1_000_000).unwrap();
        let f2 = cap.capture_at_timestamp(1_033_333).unwrap();
        assert_eq!(f1.bgra.len(), 640 * 360 * 4);
        assert!(f1.dirty);
        assert!(f2.dirty);
        assert_ne!(f1.bgra, f2.bgra);

        // Verify >= 3 unique RGB bar colors across row mid-height
        let row = 180 * f1.stride;
        let mut colors = HashSet::new();
        for x in (0..640).step_by(40) {
            let off = row + x * 4;
            colors.insert([f1.bgra[off], f1.bgra[off + 1], f1.bgra[off + 2]]);
        }
        assert!(colors.len() >= 6);
    }

    #[test]
    fn mock_capturer_static_mode_and_pixel_override() {
        let mut cap = MockCapturer::new(320, 180, 60).unwrap();
        cap.set_static_mode(true);
        let f1 = cap.capture_at_timestamp(1000).unwrap();
        let f2 = cap.capture_at_timestamp(2000).unwrap();
        assert!(f1.dirty);
        assert!(!f2.dirty);

        cap.set_pixel_override(Some([0x11, 0x22, 0x33, 0xff]));
        let f3 = cap.capture_at_timestamp(3000).unwrap();
        assert!(f3.dirty);
    }
}
