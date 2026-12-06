pub mod dxgi;
pub mod mock;
pub mod wgc;

use crate::config::CaptureMode;
use crate::error::HostError;
use crate::pipeline::hash_frame_bytes;

pub use dxgi::DxgiCapturer;
pub use mock::MockCapturer;
pub use wgc::WgcCapturer;

/// Captured raw BGRA8 desktop frame.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub seq: u64,
    pub timestamp_us: u64,
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub bgra: Vec<u8>,
    pub dirty: bool,
    pub frame_hash: u64,
}

impl CapturedFrame {
    /// Validates frame dimensions (even, non-zero) and buffer bounds (`bgra.len() >= stride * height`).
    pub fn validate(&self) -> Result<(), HostError> {
        if self.width == 0 || self.height == 0 {
            return Err(HostError::Capture(format!(
                "invalid frame dimensions {}x{} (must be > 0)",
                self.width, self.height
            )));
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(HostError::Capture(format!(
                "frame dimensions {}x{} must be even for NV12 encoding",
                self.width, self.height
            )));
        }
        let min_stride = (self.width as usize) * 4;
        if self.stride < min_stride {
            return Err(HostError::Capture(format!(
                "frame stride {} < width*4 ({min_stride})",
                self.stride
            )));
        }
        let required = self
            .stride
            .checked_mul(self.height as usize)
            .ok_or_else(|| HostError::Capture("frame buffer size overflow".into()))?;
        if self.bgra.len() < required {
            return Err(HostError::Capture(format!(
                "frame buffer size {} < required {required}",
                self.bgra.len()
            )));
        }
        Ok(())
    }

    pub fn compute_hash(bgra: &[u8]) -> u64 {
        hash_frame_bytes(bgra)
    }
}

/// Abstract screen capturer producing BGRA8 frames.
pub trait ScreenCapturer: Send {
    fn name(&self) -> &'static str;
    fn dimensions(&self) -> (u16, u16);
    fn fps(&self) -> u8;
    fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError>;
    fn set_target_mode(&mut self, _width: u16, _height: u16, _fps: u8) -> Result<(), HostError> {
        Ok(())
    }
    fn set_static_mode(&mut self, _static_mode: bool) {}
}

/// Auto-selecting capturer that prefers DXGI Desktop Duplication and falls back cleanly
/// to Windows.Graphics.Capture on `AccessDenied` / unsupported desktop states.
pub struct AutoCapturer {
    inner: Box<dyn ScreenCapturer>,
    allow_mock_fallback: bool,
}

impl AutoCapturer {
    pub fn new(width: u16, height: u16, fps: u8, mode: CaptureMode) -> Result<Self, HostError> {
        match mode {
            CaptureMode::Mock => Ok(Self {
                inner: Box::new(MockCapturer::new(width, height, fps)?),
                allow_mock_fallback: true,
            }),
            CaptureMode::Dxgi => Ok(Self {
                inner: Box::new(DxgiCapturer::new(fps)?),
                allow_mock_fallback: false,
            }),
            CaptureMode::Wgc => Ok(Self {
                inner: Box::new(WgcCapturer::new(fps)?),
                allow_mock_fallback: false,
            }),
            CaptureMode::Auto => {
                match DxgiCapturer::new(fps) {
                    Ok(dxgi) => Ok(Self {
                        inner: Box::new(dxgi),
                        allow_mock_fallback: false,
                    }),
                    Err(err) => {
                        tracing::warn!(error = %err, "DXGI capture init failed, falling back to WGC");
                        match WgcCapturer::new(fps) {
                            Ok(wgc) => Ok(Self {
                                inner: Box::new(wgc),
                                allow_mock_fallback: false,
                            }),
                            Err(wgc_err) => Err(HostError::Capture(format!(
                                "both DXGI ({err}) and WGC ({wgc_err}) capture failed"
                            ))),
                        }
                    }
                }
            }
        }
    }
}

impl ScreenCapturer for AutoCapturer {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn dimensions(&self) -> (u16, u16) {
        self.inner.dimensions()
    }

    fn fps(&self) -> u8 {
        self.inner.fps()
    }

    fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
        match self.inner.capture_next() {
            Ok(v) => Ok(v),
            Err(HostError::AccessDenied(reason)) if self.inner.name() == "DxgiCapturer" => {
                tracing::warn!(%reason, "DXGI hit E_ACCESSDENIED mid-capture, switching to WGC");
                let fps = self.inner.fps();
                let (w, h) = self.inner.dimensions();
                match WgcCapturer::new(fps) {
                    Ok(mut wgc) => {
                        let res = wgc.capture_next();
                        self.inner = Box::new(wgc);
                        res
                    }
                    Err(wgc_err) if self.allow_mock_fallback => {
                        tracing::warn!(%wgc_err, "WGC fallback failed, using MockCapturer");
                        let mut mock = MockCapturer::new(w, h, fps)?;
                        let res = mock.capture_next();
                        self.inner = Box::new(mock);
                        res
                    }
                    Err(wgc_err) => Err(HostError::AccessDenied(format!(
                        "DXGI access denied ({reason}); WGC fallback failed ({wgc_err})"
                    ))),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn set_target_mode(&mut self, width: u16, height: u16, fps: u8) -> Result<(), HostError> {
        self.inner.set_target_mode(width, height, fps)
    }

    fn set_static_mode(&mut self, static_mode: bool) {
        self.inner.set_static_mode(static_mode);
    }
}
