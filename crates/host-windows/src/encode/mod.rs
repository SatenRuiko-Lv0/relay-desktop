pub mod color;
pub mod mf_h264;

use crate::capture::CapturedFrame;
use crate::error::HostError;

pub use mf_h264::{parse_and_normalize_annex_b, MfH264Encoder};

/// Output of a single video encode step.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub is_idr: bool,
    pub data: Vec<u8>,
    /// Populated when SPS/PPS extradata was initialized or updated on this frame.
    pub sps_pps_extradata: Option<Vec<u8>>,
}

/// Video encoder trait boundary (`MfH264Encoder` HW/SW MFT or test encoder).
pub trait VideoEncoder: Send {
    fn backend_name(&self) -> &'static str;
    fn dimensions(&self) -> (u16, u16);
    fn fps(&self) -> u8;
    fn extradata(&self) -> &[u8];
    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<EncodedFrame, HostError>;
    fn set_bitrate(&mut self, kbps: u32) -> Result<(), HostError>;
    fn force_idr(&mut self) -> Result<(), HostError>;
    fn reconfigure(
        &mut self,
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
    ) -> Result<(), HostError>;
}
