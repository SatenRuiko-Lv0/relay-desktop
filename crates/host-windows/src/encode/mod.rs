pub mod color;
pub mod gpu_nv12;
pub mod hw_probe;
pub mod mf_h264;

use core_proto::VideoCodec;

use crate::capture::CapturedFrame;
use crate::error::HostError;

pub use mf_h264::{
    parse_and_normalize_annex_b, parse_and_normalize_for_codec, parse_and_normalize_hevc_annex_b,
    MfH264Encoder,
};

/// Output of a single video encode step.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub is_idr: bool,
    pub data: Vec<u8>,
    /// Populated when SPS/PPS (H.264) or VPS/SPS/PPS (HEVC) extradata was initialized or updated.
    pub sps_pps_extradata: Option<Vec<u8>>,
    /// `false` only when an async hardware MFT emitted a previously buffered output frame before
    /// consuming the new input frame (`StaticFrameFilter` must NOT commit the new frame's hash).
    pub fed_input: bool,
}

/// Video encoder trait boundary (`MfH264Encoder` H.264/HEVC HW/SW MFT or test encoder).
pub trait VideoEncoder: Send {
    fn backend_name(&self) -> &'static str;
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }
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
    fn reconfigure_with_codec(
        &mut self,
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
        _codec: VideoCodec,
    ) -> Result<(), HostError> {
        self.reconfigure(width, height, fps, bitrate_kbps)
    }
}
