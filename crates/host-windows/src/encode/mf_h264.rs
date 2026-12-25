use core_proto::VideoCodec;

use crate::capture::CapturedFrame;
use crate::encode::{color::bgra_to_nv12_scaled, EncodedFrame, VideoEncoder};
use crate::error::HostError;

/// Splits an Annex-B H.264 bitstream into NAL slices (without start codes).
pub fn split_annex_b_nals(bitstream: &[u8]) -> Vec<&[u8]> {
    let mut offsets = Vec::new();
    let mut i = 0;
    while i + 3 <= bitstream.len() {
        if i + 4 <= bitstream.len()
            && bitstream[i] == 0
            && bitstream[i + 1] == 0
            && bitstream[i + 2] == 0
            && bitstream[i + 3] == 1
        {
            offsets.push((i, 4usize));
            i += 4;
        } else if bitstream[i] == 0 && bitstream[i + 1] == 0 && bitstream[i + 2] == 1 {
            offsets.push((i, 3usize));
            i += 3;
        } else {
            i += 1;
        }
    }

    let mut out = Vec::with_capacity(offsets.len());
    for idx in 0..offsets.len() {
        let start = offsets[idx].0 + offsets[idx].1;
        let end = if idx + 1 < offsets.len() {
            offsets[idx + 1].0
        } else {
            bitstream.len()
        };
        if start < end {
            out.push(&bitstream[start..end]);
        }
    }
    out
}

/// Strips AUD (`nal_type == 9`), extracts SPS (`7`) & PPS (`8`) into `cached_extradata`,
/// and produces normalized Annex-B output where IDR frames start directly with `00 00 00 01 65`.
pub fn parse_and_normalize_annex_b(
    raw: &[u8],
    clean_point: bool,
    cached_extradata: &mut Vec<u8>,
) -> EncodedFrame {
    let nals = split_annex_b_nals(raw);
    let mut sps_nals: Vec<Vec<u8>> = Vec::new();
    let mut pps_nals: Vec<Vec<u8>> = Vec::new();
    let mut vcl_nals: Vec<Vec<u8>> = Vec::new();
    let mut other_nals: Vec<Vec<u8>> = Vec::new();
    let mut has_idr = clean_point;

    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        match nal_type {
            9 => continue, // Strip Access Unit Delimiter (AUD)
            7 => {
                let mut normalized = nal.to_vec();
                normalized[0] = 0x67;
                sps_nals.push(normalized);
            }
            8 => {
                let mut normalized = nal.to_vec();
                normalized[0] = 0x68;
                pps_nals.push(normalized);
            }
            5 => {
                has_idr = true;
                let mut normalized = nal.to_vec();
                normalized[0] = 0x65;
                vcl_nals.push(normalized);
            }
            1 => {
                vcl_nals.push(nal.to_vec());
            }
            _ => {
                other_nals.push(nal.to_vec());
            }
        }
    }

    let mut updated_extradata = None;
    if !sps_nals.is_empty() && !pps_nals.is_empty() {
        let mut ext = Vec::new();
        for s in &sps_nals {
            ext.extend_from_slice(&[0, 0, 0, 1]);
            ext.extend_from_slice(s);
        }
        for p in &pps_nals {
            ext.extend_from_slice(&[0, 0, 0, 1]);
            ext.extend_from_slice(p);
        }
        if *cached_extradata != ext {
            *cached_extradata = ext.clone();
            updated_extradata = Some(ext);
        }
    }

    let mut data = Vec::with_capacity(raw.len());
    for vcl in &vcl_nals {
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(vcl);
    }
    for oth in &other_nals {
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(oth);
    }

    EncodedFrame {
        is_idr: has_idr,
        data,
        sps_pps_extradata: updated_extradata,
        fed_input: true,
    }
}

/// Strips HEVC AUD (`nal_type == 35`), extracts VPS (`32`), SPS (`33`), and PPS (`34`) in
/// canonical `VPS + SPS + PPS` order into `cached_extradata` (matching Android HEVC `csd-0`),
/// and detects HEVC IRAP keyframes (`IDR_W_RADL = 19`, `IDR_N_LP = 20`, `CRA_NUT = 21`).
pub fn parse_and_normalize_hevc_annex_b(
    raw: &[u8],
    clean_point: bool,
    cached_extradata: &mut Vec<u8>,
) -> EncodedFrame {
    let nals = split_annex_b_nals(raw);
    let mut vps_nals: Vec<Vec<u8>> = Vec::new();
    let mut sps_nals: Vec<Vec<u8>> = Vec::new();
    let mut pps_nals: Vec<Vec<u8>> = Vec::new();
    let mut vcl_nals: Vec<Vec<u8>> = Vec::new();
    let mut other_nals: Vec<Vec<u8>> = Vec::new();
    let mut has_idr = clean_point;

    for nal in nals {
        if nal.len() < 2 {
            continue;
        }
        let nal_type = (nal[0] >> 1) & 0x3F;
        match nal_type {
            35 => continue, // Strip HEVC Access Unit Delimiter (AUD)
            32 => vps_nals.push(nal.to_vec()),
            33 => sps_nals.push(nal.to_vec()),
            34 => pps_nals.push(nal.to_vec()),
            19..=21 => {
                has_idr = true;
                vcl_nals.push(nal.to_vec());
            }
            0..=31 => vcl_nals.push(nal.to_vec()),
            _ => other_nals.push(nal.to_vec()),
        }
    }

    let mut updated_extradata = None;
    if !vps_nals.is_empty() && !sps_nals.is_empty() && !pps_nals.is_empty() {
        let mut ext = Vec::new();
        for v in &vps_nals {
            ext.extend_from_slice(&[0, 0, 0, 1]);
            ext.extend_from_slice(v);
        }
        for s in &sps_nals {
            ext.extend_from_slice(&[0, 0, 0, 1]);
            ext.extend_from_slice(s);
        }
        for p in &pps_nals {
            ext.extend_from_slice(&[0, 0, 0, 1]);
            ext.extend_from_slice(p);
        }
        if *cached_extradata != ext {
            *cached_extradata = ext.clone();
            updated_extradata = Some(ext);
        }
    }

    let mut data = Vec::with_capacity(raw.len());
    for vcl in &vcl_nals {
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(vcl);
    }
    for oth in &other_nals {
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(oth);
    }

    EncodedFrame {
        is_idr: has_idr,
        data,
        sps_pps_extradata: updated_extradata,
        fed_input: true,
    }
}

/// Dispatches Annex-B NAL parsing & parameter-set extraction by active `VideoCodec`.
pub fn parse_and_normalize_for_codec(
    codec: VideoCodec,
    raw: &[u8],
    clean_point: bool,
    cached_extradata: &mut Vec<u8>,
) -> EncodedFrame {
    match codec {
        VideoCodec::Hevc => parse_and_normalize_hevc_annex_b(raw, clean_point, cached_extradata),
        _ => parse_and_normalize_annex_b(raw, clean_point, cached_extradata),
    }
}

/// Clamps MFT sample duration to `[base_dur, 2 * base_dur]` so post-idle resumes do not grant
/// half the VBV buffer to the first frame (causing IDR/P spikes and subsequent macroblocking).
pub(crate) fn clamp_mft_frame_duration_100ns(delta_100ns: Option<i64>, fps: u8) -> i64 {
    let base_dur_100ns = (10_000_000i64 / fps.max(1) as i64).max(1);
    let max_dur_100ns = base_dur_100ns.saturating_mul(2);
    delta_100ns
        .unwrap_or(base_dur_100ns)
        .clamp(base_dur_100ns, max_dur_100ns)
}

/// Adaptive `(MinQP, MaxQP)` bounds letting WAN/preview low bitrates meet target rate control
/// without overflowing VBV while preserving crisp detail at high LAN bitrates.
pub(crate) fn compute_mft_qp_bounds(bitrate_kbps: u32) -> (u32, u32) {
    let max_qp = if bitrate_kbps <= 1_500 {
        50
    } else if bitrate_kbps <= 4_000 {
        46
    } else {
        42
    };
    (18, max_qp)
}

/// Computes long GOP length (`5 min`) capped strictly below `u16::MAX` (`<= 30_000`) so high-Hz
/// modes (e.g. `240 fps`) never overflow driver GOP fields.
pub(crate) fn compute_mft_gop_size(fps: u8) -> u32 {
    (fps.max(1) as u32).saturating_mul(300).min(30_000)
}

/// Tracks 1-frame-pipelined async HW MFT `ForceKeyFrame` state without emitting double back-to-back
/// IDRs when `ProcessInput(N)` outputs buffered P-frame `N-1`. Returns `(rearm_force_idr, in_pipe)`.
pub(crate) fn advance_idr_pipeline_state(
    is_async: bool,
    need_idr: bool,
    fed_input: bool,
    got_idr: bool,
    in_pipeline: u8,
) -> (bool, u8) {
    if got_idr {
        return (false, 0);
    }
    if !is_async {
        return (need_idr, 0);
    }
    if !fed_input {
        return (need_idr, in_pipeline);
    }
    if need_idr {
        (false, in_pipeline.saturating_add(1).min(2))
    } else if in_pipeline >= 2 {
        // Driver failed to produce an IDR after 2 subsequent inputs; re-assert once.
        (true, 0)
    } else if in_pipeline > 0 {
        (false, in_pipeline + 1)
    } else {
        (false, 0)
    }
}

pub(crate) fn is_hevc_reorder_rejection(err: &HostError) -> bool {
    err.to_string().contains("sps_max_num_reorder_pics")
}

/// Adds a zero-copy bonus when a hardware MFT candidate resides on the same adapter as the DXGI
/// capture device, avoiding 16 MB GPU->CPU readback + PCIe upload per frame on hybrid laptops.
pub(crate) fn rank_hw_mft_with_shared_match(base_score: u32, candidate_matches_shared: bool) -> u32 {
    if candidate_matches_shared {
        base_score.saturating_add(250)
    } else {
        base_score
    }
}

/// Computes a low-burst VBV buffer size scaled by bitrate (`0.35s` independent of FPS) with
/// resolution-aware floors/caps (`160..512 KiB` up to 1000p, `320..1024 KiB` above 1000p when
/// bitrate >= `2000 kbps`; allowing down to `32 KiB` below `2000 kbps`).
pub fn compute_vbv_bytes_for_dims(
    bitrate_kbps: u32,
    _pacing_fps: u8,
    width: u16,
    height: u16,
) -> u32 {
    let vbv_035s = (bitrate_kbps as u64).saturating_mul(350) / 8;
    let hi_res = height > 1000 || width > 1700;
    let (floor, cap) = if bitrate_kbps < 2_000 {
        (32 * 1024u64, 512 * 1024u64)
    } else if hi_res {
        (320 * 1024u64, 1024 * 1024u64)
    } else {
        (160 * 1024u64, 512 * 1024u64)
    };
    vbv_035s.clamp(floor, cap) as u32
}

/// Computes a low-burst VBV buffer size (`0.35s` of bitrate, assuming <=1000p bounds).
pub fn compute_vbv_bytes(bitrate_kbps: u32, pacing_fps: u8) -> u32 {
    compute_vbv_bytes_for_dims(bitrate_kbps, pacing_fps, 1280, 720)
}

struct ExpGolombReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> ExpGolombReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let b = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((b >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        if self.bit_pos.checked_add(n)? > self.data.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos += n;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        Some(((1u64 << zeros) - 1 + suffix as u64) as u32)
    }

    fn read_se(&mut self) -> Option<i32> {
        let ue = self.read_ue()?;
        let mag = (ue as i64 + 1) / 2;
        Some(if ue & 1 == 1 { mag as i32 } else { -mag as i32 })
    }

    fn skip_hrd(&mut self) -> Option<()> {
        let cpb_cnt_minus1 = self.read_ue()? as usize;
        self.skip_bits(8)?;
        for _ in 0..=cpb_cnt_minus1 {
            self.read_ue()?;
            self.read_ue()?;
            self.skip_bits(1)?;
        }
        self.skip_bits(20)
    }
}

/// Extracts `(profile_idc, max_num_reorder_frames, max_dec_frame_buffering)` from the first
/// H.264 SPS NAL unit found inside an Annex-B bitstream so logs verify decoder reorder latency.
pub fn inspect_h264_sps_reorder_frames(annex_b: &[u8]) -> Option<(u8, Option<u32>, Option<u32>)> {
    let mut i = 0usize;
    let mut sps_start = None;
    let mut sps_end = annex_b.len();
    while i + 3 < annex_b.len() {
        let sc_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        if sps_start.is_some() {
            sps_end = i;
            break;
        }
        let body = i + sc_len;
        if body < annex_b.len() && (annex_b[body] & 0x1F) == 7 {
            sps_start = Some(body + 1);
        }
        i = body;
    }
    let start = sps_start?;
    let raw = &annex_b[start..sps_end];
    let mut rbsp = Vec::with_capacity(raw.len());
    let mut zeros = 0u8;
    for &b in raw {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    let mut r = ExpGolombReader::new(&rbsp);
    let profile_idc = r.read_bits(8)? as u8;
    r.skip_bits(16)?; // constraint flags + level_idc
    r.read_ue()?; // seq_parameter_set_id
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = r.read_ue()?;
        if chroma == 3 {
            r.skip_bits(1)?;
        }
        r.read_ue()?;
        r.read_ue()?;
        r.skip_bits(1)?;
        if r.read_bit()? == 1 {
            let count = if chroma != 3 { 8 } else { 12 };
            for idx in 0..count {
                if r.read_bit()? == 1 {
                    let size = if idx < 6 { 16 } else { 64 };
                    let mut last = 8i32;
                    let mut next = 8i32;
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.read_se()? + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.read_ue()?; // log2_max_frame_num_minus4
    let poc_type = r.read_ue()?;
    if poc_type == 0 {
        r.read_ue()?;
    } else if poc_type == 1 {
        r.skip_bits(1)?;
        r.read_se()?;
        r.read_se()?;
        let n = r.read_ue()?;
        for _ in 0..n {
            r.read_se()?;
        }
    }
    r.read_ue()?; // max_num_ref_frames
    r.skip_bits(1)?;
    r.read_ue()?;
    r.read_ue()?;
    if r.read_bit()? == 0 {
        r.skip_bits(1)?;
    }
    r.skip_bits(1)?;
    if r.read_bit()? == 1 {
        for _ in 0..4 {
            r.read_ue()?;
        }
    }
    if r.read_bit()? == 0 {
        return Some((profile_idc, None, None));
    }
    if r.read_bit()? == 1 && r.read_bits(8)? == 255 {
        r.skip_bits(32)?;
    }
    if r.read_bit()? == 1 {
        r.skip_bits(1)?;
    }
    if r.read_bit()? == 1 {
        r.skip_bits(4)?;
        if r.read_bit()? == 1 {
            r.skip_bits(24)?;
        }
    }
    if r.read_bit()? == 1 {
        r.read_ue()?;
        r.read_ue()?;
    }
    if r.read_bit()? == 1 {
        r.skip_bits(65)?;
    }
    let nal_hrd = r.read_bit()? == 1;
    if nal_hrd {
        r.skip_hrd()?;
    }
    let vcl_hrd = r.read_bit()? == 1;
    if vcl_hrd {
        r.skip_hrd()?;
    }
    if nal_hrd || vcl_hrd {
        r.skip_bits(1)?;
    }
    r.skip_bits(1)?; // pic_struct_present_flag
    if r.read_bit()? == 0 {
        return Some((profile_idc, None, None));
    }
    r.skip_bits(1)?;
    for _ in 0..4 {
        r.read_ue()?;
    }
    let max_reorder = r.read_ue()?;
    let max_dec_buf = r.read_ue()?;
    Some((profile_idc, Some(max_reorder), Some(max_dec_buf)))
}

fn skip_hevc_profile_tier_level(r: &mut ExpGolombReader<'_>, max_sub_layers_minus1: usize) -> Option<()> {
    // general_profile_space(2), tier(1), profile_idc(5), compatibility(32), constraint(48), level_idc(8)
    r.skip_bits(2 + 1 + 5 + 32 + 48 + 8)?;
    if max_sub_layers_minus1 == 0 {
        return Some(());
    }
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub_layers_minus1 {
        sub_profile[i] = r.read_bit()? == 1;
        sub_level[i] = r.read_bit()? == 1;
    }
    for _ in max_sub_layers_minus1..8 {
        r.skip_bits(2)?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile[i] {
            r.skip_bits(88)?;
        }
        if sub_level[i] {
            r.skip_bits(8)?;
        }
    }
    Some(())
}

/// Extracts `sps_max_num_reorder_pics` for the highest temporal sub-layer from the first HEVC SPS
/// NAL unit (type `33`) in an Annex-B bitstream so drivers forcing DPB reorder delay can be
/// detected and fallen back to H.264 cleanly.
pub fn inspect_hevc_sps_reorder_pics(annex_b: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    let mut sps_start = None;
    let mut sps_end = annex_b.len();
    while i + 3 < annex_b.len() {
        let sc_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        if sps_start.is_some() {
            sps_end = i;
            break;
        }
        let body = i + sc_len;
        if body + 2 < annex_b.len() && ((annex_b[body] >> 1) & 0x3F) == 33 {
            sps_start = Some(body + 2);
        }
        i = body;
    }
    let start = sps_start?;
    let raw = &annex_b[start..sps_end];
    let mut rbsp = Vec::with_capacity(raw.len());
    let mut zeros = 0u8;
    for &b in raw {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    let mut r = ExpGolombReader::new(&rbsp);
    r.skip_bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    r.skip_bits(1)?; // sps_temporal_id_nesting_flag
    skip_hevc_profile_tier_level(&mut r, max_sub_layers_minus1)?;
    r.read_ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc == 3 {
        r.skip_bits(1)?; // separate_colour_plane_flag
    }
    r.read_ue()?; // pic_width_in_luma_samples
    r.read_ue()?; // pic_height_in_luma_samples
    if r.read_bit()? == 1 {
        for _ in 0..4 {
            r.read_ue()?;
        }
    }
    r.read_ue()?; // bit_depth_luma_minus8
    r.read_ue()?; // bit_depth_chroma_minus8
    r.read_ue()?; // log2_max_pic_order_cnt_lsb_minus4
    let sub_layer_ordering_present = r.read_bit()? == 1;
    let start_layer = if sub_layer_ordering_present {
        0
    } else {
        max_sub_layers_minus1
    };
    let mut last_reorder = None;
    for _ in start_layer..=max_sub_layers_minus1 {
        r.read_ue()?; // sps_max_dec_pic_buffering_minus1
        last_reorder = Some(r.read_ue()?); // sps_max_num_reorder_pics
        r.read_ue()?; // sps_max_latency_increase_plus1
    }
    last_reorder
}

#[cfg(windows)]
mod win_impl {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{implement, Interface, Ref};
    use windows::Win32::Foundation::{E_POINTER, HMODULE};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1,
    };
    use windows::Win32::Media::MediaFoundation::{
        eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
        eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_Base,
        eAVEncH264VProfile_High, eAVEncH264VProfile_Main, eAVEncH265VProfile_Main_420_8,
        eAVScenarioInfo_DisplayRemoting, CLSID_MSH264EncoderMFT, ICodecAPI, IMFActivate,
        IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFDXGIDeviceManager,
        IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
        MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
        MFNominalRange_16_235, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
        MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
        MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, CODECAPI_AVEncCommonBufferSize,
        CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
        CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
        CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
        CODECAPI_AVEncVideoMaxKeyframeDistance, CODECAPI_AVEncVideoMaxNumRefFrame,
        CODECAPI_AVEncVideoMaxQP, CODECAPI_AVEncVideoMinQP, CODECAPI_AVLowLatencyMode,
        CODECAPI_AVScenarioInfo,
        METransformHaveOutput, METransformNeedInput, MFASYNC_CALLBACK_QUEUE_MULTITHREADED,
        MFSampleExtension_CleanPoint, MFSTARTUP_FULL, MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        MFT_REGISTER_TYPE_INFO, MF_E_BUFFERTOOSMALL, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
        MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
        MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFMediaType_Video,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Variant::VARIANT;

    use super::*;
    use crate::config::EncoderPreference;
    use crate::encode::gpu_nv12::GpuBgraToNv12;
    use crate::encode::hw_probe::{probe_native_hw_runtimes, score_hw_mft_candidate};

    static MF_PROCESS_INIT: OnceLock<Result<(), String>> = OnceLock::new();
    static HW_MFT_INIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn ensure_mf_started() -> Result<(), HostError> {
        let res = MF_PROCESS_INIT.get_or_init(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL)
                .map_err(|e| format!("MFStartup failed: {e}"))
        });
        res.clone().map_err(HostError::Encode)
    }

    fn hw_mft_init_lock() -> &'static Mutex<()> {
        HW_MFT_INIT_LOCK.get_or_init(|| Mutex::new(()))
    }

    struct AsyncEventQueueInner {
        events: VecDeque<windows::core::Result<u32>>,
        armed: bool,
        closed: bool,
        event_gen: Option<IMFMediaEventGenerator>,
    }

    // SAFETY: `IMFMediaEventGenerator` is created in the MTA encode thread and `EndGetEvent` is
    // explicitly documented by Media Foundation to be invoked from `IMFAsyncCallback::Invoke` on
    // `MFASYNC_CALLBACK_QUEUE_MULTITHREADED`. All access to `event_gen` is guarded by `Mutex`.
    unsafe impl Send for AsyncEventQueueInner {}

    struct AsyncEventState {
        mutex: Mutex<AsyncEventQueueInner>,
        cvar: Condvar,
    }

    #[implement(IMFAsyncCallback)]
    struct MftEventCallback {
        state: Arc<AsyncEventState>,
    }

    impl IMFAsyncCallback_Impl for MftEventCallback_Impl {
        fn GetParameters(
            &self,
            pdwflags: *mut u32,
            pdwqueue: *mut u32,
        ) -> windows::core::Result<()> {
            unsafe {
                if !pdwflags.is_null() {
                    *pdwflags = 0;
                }
                if !pdwqueue.is_null() {
                    *pdwqueue = MFASYNC_CALLBACK_QUEUE_MULTITHREADED;
                }
            }
            Ok(())
        }

        fn Invoke(&self, pasyncresult: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
            let eg = {
                let mut g = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
                if g.closed {
                    g.armed = false;
                    self.state.cvar.notify_all();
                    return Ok(());
                }
                g.event_gen.clone()
            };
            let outcome = unsafe {
                match (eg, pasyncresult.as_ref()) {
                    (Some(ev_gen), Some(res)) => ev_gen.EndGetEvent(res).and_then(|ev| ev.GetType()),
                    _ => Err(windows::core::Error::from(E_POINTER)),
                }
            };
            let mut g = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
            // Clear `armed` strictly AFTER `EndGetEvent` returns so the encode thread can never
            // re-arm `BeginGetEvent` mid-callback and hit `MF_E_MULTIPLE_SUBSCRIBERS` (0xC00D36DA).
            g.armed = false;
            if !g.closed {
                g.events.push_back(outcome);
            }
            self.state.cvar.notify_one();
            Ok(())
        }
    }

    struct AsyncMftWaiter {
        event_gen: IMFMediaEventGenerator,
        state: Arc<AsyncEventState>,
        callback: IMFAsyncCallback,
    }

    impl AsyncMftWaiter {
        fn new(event_gen: IMFMediaEventGenerator) -> Self {
            let state = Arc::new(AsyncEventState {
                mutex: Mutex::new(AsyncEventQueueInner {
                    events: VecDeque::with_capacity(8),
                    armed: false,
                    closed: false,
                    event_gen: Some(event_gen.clone()),
                }),
                cvar: Condvar::new(),
            });
            let callback: IMFAsyncCallback = MftEventCallback {
                state: Arc::clone(&state),
            }
            .into();
            Self {
                event_gen,
                state,
                callback,
            }
        }

        unsafe fn next_event(&self, deadline: Instant) -> Result<u32, HostError> {
            let mut g = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(ev) = g.events.pop_front() {
                    return ev.map_err(|e| HostError::Encode(format!("async MFT EndGetEvent failed: {e}")));
                }
                if g.closed {
                    return Err(HostError::Encode("async MFT waiter closed".into()));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(HostError::Encode(
                        "async MFT timed out waiting for METransformHaveOutput".into(),
                    ));
                }
                if !g.armed {
                    g.armed = true;
                    drop(g);
                    if let Err(e) = self.event_gen.BeginGetEvent(&self.callback, None) {
                        const MF_E_MULTIPLE_SUBSCRIBERS: i32 = 0xC00D36DAu32 as i32;
                        if e.code().0 == MF_E_MULTIPLE_SUBSCRIBERS {
                            g = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
                            continue;
                        }
                        let mut g2 = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
                        g2.armed = false;
                        return Err(HostError::Encode(format!("async MFT BeginGetEvent failed: {e}")));
                    }
                    g = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let remaining = deadline.saturating_duration_since(now).min(Duration::from_millis(250));
                let (next_g, _) = self
                    .state
                    .cvar
                    .wait_timeout(g, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
            }
        }

        fn close(&self) {
            let mut g = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            g.event_gen = None;
            self.state.cvar.notify_all();
        }
    }

    struct ActiveMft {
        transform: IMFTransform,
        activate: Option<IMFActivate>,
        codec_api: Option<ICodecAPI>,
        async_waiter: Option<AsyncMftWaiter>,
        gpu_nv12: Option<GpuBgraToNv12>,
        _d3d_device: Option<ID3D11Device>,
        adapter_luid: Option<i64>,
        _dxgi_mgr: Option<IMFDXGIDeviceManager>,
        codec: VideoCodec,
        is_async: bool,
        pending_need_inputs: u32,
        provides_samples: bool,
        out_cb_size: u32,
        effective_fps: u8,
        last_vbv_bytes: u32,
        vbv_live_supported: bool,
        supports_live_bitrate: bool,
        backend_name: &'static str,
    }

    impl Drop for ActiveMft {
        fn drop(&mut self) {
            if let Some(ref waiter) = self.async_waiter {
                waiter.close();
            }
            self.async_waiter = None;
            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                    let _ = shutdown.Shutdown();
                }
                if let Some(ref activate) = self.activate {
                    let _ = activate.ShutdownObject();
                }
            }
        }
    }

    /// Windows Media Foundation H.264 encoder supporting hardware MFTs (NVENC / Intel QSV / AMF)
    /// with transparent fallback to built-in Microsoft Software H.264 MFT (`CLSID_MSH264EncoderMFT`).
    ///
    /// Note: `_mf_guard` MUST remain the **last** field so `ActiveMft::drop` and all MF/DXGI/D3D11
    /// COM objects release *before* `MFShutdown()` executes.
    pub struct MfH264Encoder {
        preference: EncoderPreference,
        requested_codec: VideoCodec,
        width: u16,
        height: u16,
        src_width: u16,
        src_height: u16,
        fps: u8,
        pacing_fps: u8,
        bitrate_kbps: u32,
        mft: ActiveMft,
        nv12_buf: Vec<u8>,
        cached_extradata: Vec<u8>,
        pending_force_idr: bool,
        pending_extradata: bool,
        idr_pending_in_pipeline: u8,
        force_h264_fallback: bool,
        logged_sps_vui: bool,
        pts_100ns: i64,
        last_encode_at: Option<Instant>,
    }

    // COM MTA objects (MFTransform + D3D11/DXGI device manager + VideoProcessor) are thread-safe to move between threads.
    unsafe impl Send for MfH264Encoder {}

    impl MfH264Encoder {
        pub fn new(
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            preference: EncoderPreference,
        ) -> Result<Self, HostError> {
            Self::new_with_codec(width, height, fps, bitrate_kbps, preference, VideoCodec::H264)
        }

        pub fn new_with_codec(
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            preference: EncoderPreference,
            codec: VideoCodec,
        ) -> Result<Self, HostError> {
            Self::new_with_src_size_and_codec(width, height, width, height, fps, bitrate_kbps, preference, codec)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn new_with_src_size_and_codec(
            src_width: u16,
            src_height: u16,
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            preference: EncoderPreference,
            codec: VideoCodec,
        ) -> Result<Self, HostError> {
            Self::new_with_src_size_codec_and_device(
                src_width,
                src_height,
                width,
                height,
                fps,
                bitrate_kbps,
                preference,
                codec,
                None,
            )
        }

        #[allow(clippy::too_many_arguments)]
        pub fn new_with_src_size_codec_and_device(
            src_width: u16,
            src_height: u16,
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            preference: EncoderPreference,
            codec: VideoCodec,
            shared_d3d11: Option<(ID3D11Device, i64)>,
        ) -> Result<Self, HostError> {
            validate_encoder_params(width, height, fps, bitrate_kbps)?;
            let sw = src_width.max(2);
            let sh = src_height.max(2);
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            ensure_mf_started()?;

            let (mft, cached_extradata) = init_mft_with_fallback(
                sw,
                sh,
                width,
                height,
                fps,
                bitrate_kbps,
                preference,
                codec,
                shared_d3d11.as_ref(),
            )?;
            let effective_fps = mft.effective_fps;
            let mut logged_sps_vui = false;
            if mft.codec == VideoCodec::H264 && !cached_extradata.is_empty() {
                log_sps_vui_once(mft.backend_name, &cached_extradata, &mut logged_sps_vui);
            }

            let force_h264_fallback = preference == EncoderPreference::Auto
                && codec == VideoCodec::Hevc
                && mft.codec == VideoCodec::H264;
            Ok(Self {
                preference,
                requested_codec: codec,
                width,
                height,
                src_width: sw,
                src_height: sh,
                fps: effective_fps,
                pacing_fps: effective_fps,
                bitrate_kbps,
                mft,
                nv12_buf: Vec::new(),
                cached_extradata,
                pending_force_idr: true,
                pending_extradata: true,
                idr_pending_in_pipeline: 0,
                force_h264_fallback,
                logged_sps_vui,
                pts_100ns: 0,
                last_encode_at: None,
            })
        }

        pub fn set_pacing_fps(&mut self, pacing_fps: u8) {
            self.pacing_fps = pacing_fps.clamp(5, self.fps.max(5));
        }

        /// Returns `true` when an async HW MFT has already accepted a `ForceKeyFrame=1` input
        /// whose corresponding IDR has not yet emerged from the 1-frame encode pipeline.
        pub fn has_idr_pending_in_pipeline(&self) -> bool {
            self.idr_pending_in_pipeline > 0
        }

        fn encode_with_current_mft(
            &mut self,
            frame: &CapturedFrame,
            force_idr: bool,
        ) -> Result<EncodedFrame, HostError> {
            let mut need_idr =
                (force_idr || self.pending_force_idr) && self.idr_pending_in_pipeline == 0;
            if need_idr {
                if let Some(ref api) = self.mft.codec_api {
                    unsafe {
                        let v = VARIANT::from(1u32);
                        let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
                    }
                }
                self.pending_force_idr = false;
            }

            let now = Instant::now();
            let delta_100ns = self
                .last_encode_at
                .map(|prev| (now.saturating_duration_since(prev).as_nanos() / 100) as i64);
            let duration_100ns = clamp_mft_frame_duration_100ns(delta_100ns, self.fps);
            let pts = self.pts_100ns;
            self.src_width = frame.width;
            self.src_height = frame.height;
            let want_dims = (frame.width, frame.height, self.width, self.height);
            if let Some(ref gpu) = self.mft.gpu_nv12 {
                if gpu.dims() != want_dims {
                    let recreated = if let Some(ref d3d_dev) = self.mft._d3d_device {
                        match unsafe {
                            GpuBgraToNv12::new(
                                d3d_dev,
                                frame.width,
                                frame.height,
                                self.width,
                                self.height,
                                self.fps,
                            )
                        } {
                            Ok(g) => Some(g),
                            Err(err) => {
                                tracing::warn!(
                                    backend = self.mft.backend_name,
                                    ?want_dims,
                                    %err,
                                    "GpuBgraToNv12 rebuild failed; falling back to CPU BGRA->NV12 scaler"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if recreated.is_none() {
                        self.mft.backend_name = match self.mft.codec {
                            VideoCodec::Hevc => "HW_HEVC_MFT",
                            _ => "HW_H264_MFT",
                        };
                    }
                    self.mft.gpu_nv12 = recreated;
                }
            }
            let active_codec = self.mft.codec;
            let zero_copy_gpu_surf = frame.gpu_surface.as_ref().filter(|g| {
                self.mft
                    ._d3d_device
                    .as_ref()
                    .is_some_and(|d| d.as_raw() == g.device.as_raw())
                    && self.mft.gpu_nv12.is_some()
            });
            let cpu_bgra_fallback = if zero_copy_gpu_surf.is_none() && frame.bgra.is_empty() {
                Some(frame.ensure_cpu_bgra()?)
            } else {
                None
            };
            let bgra_slice: &[u8] = match cpu_bgra_fallback.as_deref() {
                Some(v) => v.as_slice(),
                None => frame.bgra.as_slice(),
            };
            let ((raw_bytes, clean_point, stream_extradata), fed_input) = if self.mft.is_async {
                if self.mft.gpu_nv12.is_none() {
                    bgra_to_nv12_scaled(
                        bgra_slice,
                        frame.width as usize,
                        frame.height as usize,
                        frame.stride,
                        self.width as usize,
                        self.height as usize,
                        &mut self.nv12_buf,
                    )?;
                }
                const MAX_ASYNC_PREFILL_ATTEMPTS: usize = 4;
                let mut cur_pts = pts;
                let mut result = None;
                // Upload CPU BGRA once before prefill loop; each attempt builds a fresh IMFSample
                // backed by a distinct free NV12 ring slot or sysmem buffer so in-flight samples
                // are never mutated or aliased across retries.
                if zero_copy_gpu_surf.is_none() {
                    if let Some(ref gpu) = self.mft.gpu_nv12 {
                        unsafe {
                            gpu.upload_bgra(bgra_slice, frame.stride)?;
                        }
                    }
                }
                for _attempt in 0..MAX_ASYNC_PREFILL_ATTEMPTS {
                    let in_sample = if let Some(ref mut gpu) = self.mft.gpu_nv12 {
                        if let Some(gpu_surf) = zero_copy_gpu_surf {
                            unsafe {
                                gpu.convert_texture_to_nv12_sample(
                                    gpu_surf,
                                    cur_pts,
                                    duration_100ns,
                                )?
                            }
                        } else {
                            unsafe { gpu.convert_uploaded_to_nv12_sample(cur_pts, duration_100ns)? }
                        }
                    } else {
                        unsafe { create_nv12_sample(&self.nv12_buf, cur_pts, duration_100ns)? }
                    };
                    match unsafe {
                        encode_async_sample(&mut self.mft, &in_sample, self.width, self.height)?
                    } {
                        AsyncEncodeOutcome::Output { sample, fed_input } => {
                            if fed_input {
                                self.pts_100ns = cur_pts.saturating_add(duration_100ns);
                                self.last_encode_at = Some(now);
                            } else {
                                self.pts_100ns = cur_pts;
                            }
                            result = Some((sample, fed_input));
                            break;
                        }
                        AsyncEncodeOutcome::NeedMoreInput { stream_extradata } => {
                            if let Some(ext) = stream_extradata {
                                if !ext.is_empty() && self.cached_extradata != ext {
                                    self.cached_extradata = ext;
                                    self.pending_extradata = true;
                                }
                            }
                            if need_idr {
                                self.idr_pending_in_pipeline =
                                    self.idr_pending_in_pipeline.saturating_add(1).min(2);
                                need_idr = false;
                            }
                            // HW MFT startup pipeline prefill requested another input before its
                            // first METransformHaveOutput; advance PTS and feed next fresh sample.
                            cur_pts = cur_pts.saturating_add(duration_100ns);
                            self.pts_100ns = cur_pts;
                            self.last_encode_at = Some(now);
                        }
                    }
                }
                result.ok_or_else(|| {
                    HostError::Encode(
                        "async MFT requested more prefill inputs without producing output".into(),
                    )
                })?
            } else {
                let in_sample = if let Some(ref mut gpu) = self.mft.gpu_nv12 {
                    if let Some(gpu_surf) = zero_copy_gpu_surf {
                        unsafe {
                            gpu.convert_texture_to_nv12_sample(
                                gpu_surf,
                                pts,
                                duration_100ns,
                            )?
                        }
                    } else {
                        unsafe {
                            gpu.convert_to_dxgi_sample(bgra_slice, frame.stride, pts, duration_100ns)?
                        }
                    }
                } else {
                    bgra_to_nv12_scaled(
                        bgra_slice,
                        frame.width as usize,
                        frame.height as usize,
                        frame.stride,
                        self.width as usize,
                        self.height as usize,
                        &mut self.nv12_buf,
                    )?;
                    unsafe { create_nv12_sample(&self.nv12_buf, pts, duration_100ns)? }
                };
                let sample =
                    unsafe { encode_sync_sample(&mut self.mft, &in_sample, self.width, self.height)? };
                self.pts_100ns = self.pts_100ns.saturating_add(duration_100ns);
                self.last_encode_at = Some(now);
                (sample, true)
            };
            let _ = fed_input;

            if let Some(ext) = stream_extradata {
                if !ext.is_empty() && self.cached_extradata != ext {
                    self.cached_extradata = ext;
                    self.pending_extradata = true;
                }
            }

            let mut parsed = parse_and_normalize_for_codec(
                active_codec,
                &raw_bytes,
                clean_point,
                &mut self.cached_extradata,
            );
            parsed.fed_input = fed_input;
            let (rearm_idr, next_in_pipe) = advance_idr_pipeline_state(
                self.mft.is_async,
                need_idr,
                fed_input,
                parsed.is_idr,
                self.idr_pending_in_pipeline,
            );
            self.idr_pending_in_pipeline = next_in_pipe;
            if rearm_idr {
                self.pending_force_idr = true;
            } else if parsed.is_idr {
                self.pending_force_idr = false;
            }
            if self.pending_extradata
                && parsed.sps_pps_extradata.is_none()
                && !self.cached_extradata.is_empty()
            {
                parsed.sps_pps_extradata = Some(self.cached_extradata.clone());
            }
            if parsed.sps_pps_extradata.is_some() {
                if let Some(ref ext) = parsed.sps_pps_extradata {
                    if active_codec == VideoCodec::H264 && !self.logged_sps_vui {
                        log_sps_vui_once(self.mft.backend_name, ext, &mut self.logged_sps_vui);
                    } else if active_codec == VideoCodec::Hevc && !self.logged_sps_vui {
                        let reorder = inspect_hevc_sps_reorder_pics(ext);
                        self.logged_sps_vui = true;
                        tracing::info!(
                            backend = self.mft.backend_name,
                            ?reorder,
                            "HEVC emitted SPS reorder capabilities"
                        );
                        if reorder.is_some_and(|r| r > 0)
                            && self.preference == EncoderPreference::Auto
                        {
                            return Err(HostError::Encode(format!(
                                "HEVC encoder lazily reported sps_max_num_reorder_pics={reorder:?} > 0 (unsafe DPB latency)"
                            )));
                        }
                    }
                }
                self.pending_extradata = false;
            }
            if parsed.data.is_empty() {
                return Err(HostError::Encode(
                    "MFT produced empty video payload after NAL normalization".into(),
                ));
            }
            Ok(parsed)
        }
        /// Encodes `frame` at an explicit even target dimension `(target_w, target_h)`,
        /// downscaling BGRA -> NV12 on GPU via `ID3D11VideoProcessor` (with 4-thread CPU fallback
        /// when GPU processor initialization fails) whenever `target != frame` dimensions.
        pub fn encode_to_size(
            &mut self,
            frame: &CapturedFrame,
            target_w: u16,
            target_h: u16,
            force_idr: bool,
        ) -> Result<EncodedFrame, HostError> {
            frame.validate()?;
            let enc_w = (target_w.max(2) & !1).max(2);
            let enc_h = (target_h.max(2) & !1).max(2);
            if enc_w != self.width || enc_h != self.height {
                self.reconfigure_with_codec(
                    enc_w,
                    enc_h,
                    self.fps,
                    self.bitrate_kbps,
                    self.requested_codec,
                )?;
            }
            self.encode_inner(frame, force_idr)
        }

        /// Returns `Some((src_w, src_h, dst_w, dst_h))` if GPU `ID3D11VideoProcessor` scaling/NV12
        /// conversion is currently active.
        pub fn gpu_nv12_dims(&self) -> Option<(u16, u16, u16, u16)> {
            self.mft.gpu_nv12.as_ref().map(|g| g.dims())
        }

        /// Returns the DXGI adapter LUID backing the active hardware encoder's D3D11 device.
        pub fn shared_d3d11_luid(&self) -> Option<i64> {
            self.mft.adapter_luid
        }

        /// Returns `true` when GPU `ID3D11VideoProcessor` zero-copy conversion is bound to the
        /// exact same `ID3D11Device` pointer as `dev`.
        pub fn uses_shared_d3d11_device(&self, dev: &ID3D11Device) -> bool {
            self.mft
                .gpu_nv12
                .as_ref()
                .is_some_and(|g| g.device().as_raw() == dev.as_raw())
        }

        /// Returns `true` when the active MFT reliably honors live `ICodecAPI::MeanBitRate`
        /// updates without requiring an MFT rebuild (`MS_SW_H264_MFT`, NVIDIA NVENC `VEN_10DE`,
        /// and AMD AMF `VEN_1002`). Intel QSV (`VEN_8086`) and unknown vendors return `false`.
        pub fn supports_reliable_live_bitrate(&self) -> bool {
            self.mft.supports_live_bitrate
        }

        /// Reconfigures the active MFT with explicit capture source dimensions so `GpuBgraToNv12`
        /// initializes once with exact `(src_width, src_height) -> (width, height)` scaling.
        #[allow(clippy::too_many_arguments)]
        pub fn reconfigure_with_src_and_codec(
            &mut self,
            src_width: u16,
            src_height: u16,
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            codec: VideoCodec,
        ) -> Result<(), HostError> {
            self.reconfigure_with_src_codec_and_device(
                src_width,
                src_height,
                width,
                height,
                fps,
                bitrate_kbps,
                codec,
                None,
            )
        }

        #[allow(clippy::too_many_arguments)]
        pub fn reconfigure_with_src_codec_and_device(
            &mut self,
            src_width: u16,
            src_height: u16,
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            codec: VideoCodec,
            shared_d3d11: Option<(ID3D11Device, i64)>,
        ) -> Result<(), HostError> {
            validate_encoder_params(width, height, fps, bitrate_kbps)?;
            let sw = (src_width.max(2) & !1).max(2);
            let sh = (src_height.max(2) & !1).max(2);
            let effective_codec = if self.force_h264_fallback
                && self.preference == EncoderPreference::Auto
                && codec == VideoCodec::Hevc
            {
                VideoCodec::H264
            } else {
                codec
            };
            let (mft, ext) = init_mft_with_fallback(
                sw,
                sh,
                width,
                height,
                fps,
                bitrate_kbps,
                self.preference,
                effective_codec,
                shared_d3d11.as_ref(),
            )?;
            if self.preference == EncoderPreference::Auto
                && effective_codec == VideoCodec::Hevc
                && mft.codec == VideoCodec::H264
            {
                self.force_h264_fallback = true;
            }
            self.requested_codec = codec;
            self.src_width = sw;
            self.src_height = sh;
            self.width = width;
            self.height = height;
            self.fps = mft.effective_fps;
            self.pacing_fps = self.pacing_fps.clamp(5, self.fps.max(5));
            self.bitrate_kbps = bitrate_kbps;
            self.mft = mft;
            self.cached_extradata = ext;
            self.pending_force_idr = true;
            self.pending_extradata = true;
            self.idr_pending_in_pipeline = 0;
            self.logged_sps_vui = false;
            self.last_encode_at = None;
            if self.mft.codec == VideoCodec::H264 && !self.cached_extradata.is_empty() {
                log_sps_vui_once(
                    self.mft.backend_name,
                    &self.cached_extradata,
                    &mut self.logged_sps_vui,
                );
            }
            Ok(())
        }

        fn encode_inner(
            &mut self,
            frame: &CapturedFrame,
            force_idr: bool,
        ) -> Result<EncodedFrame, HostError> {

            match self.encode_with_current_mft(frame, force_idr) {
                Ok(out) => Ok(out),
                Err(hw_err)
                    if self.mft.backend_name != "MS_SW_H264_MFT"
                        && self.preference == EncoderPreference::Auto =>
                {
                    let failed_backend = self.mft.backend_name;
                    let failed_codec = self.mft.codec;
                    let hevc_reorder_rejected =
                        failed_codec == VideoCodec::Hevc && is_hevc_reorder_rejection(&hw_err);
                    if hevc_reorder_rejected {
                        self.force_h264_fallback = true;
                    }
                    // Step 1: If GPU DXGI NV12 path failed (and it wasn't an HEVC reorder-pics
                    // rejection, which sysmem HEVC shares), retry sysmem HW MFT on the same codec.
                    if self.mft.gpu_nv12.is_some() && !hevc_reorder_rejected {
                        tracing::warn!(
                            backend = failed_backend,
                            error = %hw_err,
                            "DXGI GPU NV12 MFT encode failed, falling back to sysmem HW MFT"
                        );
                        if let Ok((sys_mft, ext)) = init_hardware_mft(
                            self.src_width,
                            self.src_height,
                            self.width,
                            self.height,
                            self.fps,
                            self.bitrate_kbps,
                            failed_codec,
                            false,
                            None,
                        ) {
                            self.fps = sys_mft.effective_fps;
                            self.mft = sys_mft;
                            self.cached_extradata = ext;
                            self.pending_force_idr = true;
                            self.pending_extradata = true;
                            self.idr_pending_in_pipeline = 0;
                            self.logged_sps_vui = false;
                            self.last_encode_at = None;
                            if let Ok(mut out) = self.encode_with_current_mft(frame, true) {
                                if out.sps_pps_extradata.is_none()
                                    && !self.cached_extradata.is_empty()
                                {
                                    out.sps_pps_extradata = Some(self.cached_extradata.clone());
                                }
                                return Ok(out);
                            }
                        }
                    }

                    // Step 2: If HEVC HW failed, try H.264 HW before falling back to SW H.264.
                    if failed_codec == VideoCodec::Hevc {
                        tracing::warn!(
                            error = %hw_err,
                            "HW HEVC MFT encode failed, falling back to HW H.264 MFT"
                        );
                        let shared_d3d11 = frame
                            .gpu_surface
                            .as_ref()
                            .map(|g| (g.device.clone(), g.adapter_luid));
                        if let Ok((h264_hw, ext)) = init_hardware_mft(
                            self.src_width,
                            self.src_height,
                            self.width,
                            self.height,
                            self.fps,
                            self.bitrate_kbps,
                            VideoCodec::H264,
                            true,
                            shared_d3d11.as_ref(),
                        ) {
                            self.fps = h264_hw.effective_fps;
                            self.mft = h264_hw;
                            self.cached_extradata = ext;
                            self.pending_force_idr = true;
                            self.pending_extradata = true;
                            self.idr_pending_in_pipeline = 0;
                            self.logged_sps_vui = false;
                            self.last_encode_at = None;
                            if let Ok(mut out) = self.encode_with_current_mft(frame, true) {
                                if out.sps_pps_extradata.is_none()
                                    && !self.cached_extradata.is_empty()
                                {
                                    out.sps_pps_extradata = Some(self.cached_extradata.clone());
                                }
                                return Ok(out);
                            }
                        }
                    }

                    // Step 3: Ultimate guaranteed fallback to built-in Microsoft Software H.264 MFT.
                    tracing::warn!(
                        backend = failed_backend,
                        error = %hw_err,
                        "HW MFT encode failed, falling back to MS_SW_H264_MFT"
                    );
                    let (sw_mft, ext) = init_software_mft(
                        self.width,
                        self.height,
                        self.fps,
                        self.bitrate_kbps,
                    )?;
                    self.fps = sw_mft.effective_fps;
                    self.mft = sw_mft;
                    self.cached_extradata = ext;
                    self.pending_force_idr = true;
                    self.pending_extradata = true;
                    self.idr_pending_in_pipeline = 0;
                    self.logged_sps_vui = false;
                    self.last_encode_at = None;
                    let mut out = self.encode_with_current_mft(frame, true)?;
                    if out.sps_pps_extradata.is_none() && !self.cached_extradata.is_empty() {
                        out.sps_pps_extradata = Some(self.cached_extradata.clone());
                    }
                    Ok(out)
                }
                Err(e) => Err(e),
            }
        }
    }

    impl VideoEncoder for MfH264Encoder {
        fn backend_name(&self) -> &'static str {
            self.mft.backend_name
        }

        fn codec(&self) -> VideoCodec {
            self.mft.codec
        }

        fn dimensions(&self) -> (u16, u16) {
            (self.width, self.height)
        }

        fn fps(&self) -> u8 {
            self.fps
        }

        fn extradata(&self) -> &[u8] {
            &self.cached_extradata
        }

        fn encode(
            &mut self,
            frame: &CapturedFrame,
            force_idr: bool,
        ) -> Result<EncodedFrame, HostError> {
            self.encode_to_size(frame, frame.width, frame.height, force_idr)
        }

        fn set_bitrate(&mut self, kbps: u32) -> Result<(), HostError> {
            let clamped = kbps.max(core_proto::frame::MIN_BITRATE_KBPS);
            let prev_kbps = self.bitrate_kbps;
            self.bitrate_kbps = clamped;
            if let Some(ref api) = self.mft.codec_api {
                unsafe {
                    let mean_bps = clamped.saturating_mul(1000);
                    let max_bps = mean_bps.saturating_mul(5) / 4;
                    if clamped >= prev_kbps {
                        let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
                        if let Err(err) =
                            api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(mean_bps))
                        {
                            tracing::warn!(
                                backend = self.mft.backend_name,
                                kbps = clamped,
                                %err,
                                "ICodecAPI MeanBitRate live update rejected"
                            );
                        }
                    } else {
                        if let Err(err) =
                            api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(mean_bps))
                        {
                            tracing::warn!(
                                backend = self.mft.backend_name,
                                kbps = clamped,
                                %err,
                                "ICodecAPI MeanBitRate live update rejected"
                            );
                        }
                        let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
                    }
                    let (_, new_max_qp) = compute_mft_qp_bounds(clamped);
                    let (_, prev_max_qp) = compute_mft_qp_bounds(prev_kbps);
                    if new_max_qp != prev_max_qp {
                        let _ = api.SetValue(&CODECAPI_AVEncVideoMaxQP, &VARIANT::from(new_max_qp));
                    }
                    if self.mft.vbv_live_supported {
                        let vbv_bytes = compute_vbv_bytes_for_dims(
                            clamped,
                            self.pacing_fps,
                            self.width,
                            self.height,
                        );
                        let prev = self.mft.last_vbv_bytes.max(1);
                        let diff = vbv_bytes.abs_diff(prev);
                        if diff.saturating_mul(4) >= prev {
                            match api
                                .SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes))
                            {
                                Ok(()) => self.mft.last_vbv_bytes = vbv_bytes,
                                Err(err) => {
                                    tracing::info!(
                                        backend = self.mft.backend_name,
                                        vbv_bytes,
                                        %err,
                                        "live VBV BufferSize update unsupported; pinning initial VBV"
                                    );
                                    self.mft.vbv_live_supported = false;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        }

        fn force_idr(&mut self) -> Result<(), HostError> {
            self.pending_force_idr = true;
            if let Some(ref api) = self.mft.codec_api {
                unsafe {
                    let v = VARIANT::from(1u32);
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
                }
            }
            Ok(())
        }

        fn reconfigure(
            &mut self,
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
        ) -> Result<(), HostError> {
            self.reconfigure_with_codec(width, height, fps, bitrate_kbps, self.requested_codec)
        }

        fn reconfigure_with_codec(
            &mut self,
            width: u16,
            height: u16,
            fps: u8,
            bitrate_kbps: u32,
            codec: VideoCodec,
        ) -> Result<(), HostError> {
            self.reconfigure_with_src_and_codec(
                self.src_width,
                self.src_height,
                width,
                height,
                fps,
                bitrate_kbps,
                codec,
            )
        }
    }

    fn validate_encoder_params(
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
    ) -> Result<(), HostError> {
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(HostError::Encode(format!(
                "H.264 encoder dimensions {width}x{height} must be even and >= 2"
            )));
        }
        if fps == 0 {
            return Err(HostError::Encode("H.264 encoder fps must be > 0".into()));
        }
        if bitrate_kbps < core_proto::frame::MIN_BITRATE_KBPS {
            return Err(HostError::Encode(format!(
                "bitrate_kbps {bitrate_kbps} below minimum {}",
                core_proto::frame::MIN_BITRATE_KBPS
            )));
        }
        Ok(())
    }

    fn log_sps_vui_once(backend: &str, annex_b: &[u8], logged: &mut bool) {
        if *logged {
            return;
        }
        if let Some((profile_idc, max_reorder, max_dec_buf)) =
            inspect_h264_sps_reorder_frames(annex_b)
        {
            *logged = true;
            tracing::info!(
                backend,
                profile_idc,
                ?max_reorder,
                ?max_dec_buf,
                "H.264 emitted SPS VUI reorder capabilities"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn init_mft_with_fallback(
        src_width: u16,
        src_height: u16,
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
        preference: EncoderPreference,
        codec: VideoCodec,
        shared_d3d11: Option<&(ID3D11Device, i64)>,
    ) -> Result<(ActiveMft, Vec<u8>), HostError> {
        let target_codec = match codec {
            VideoCodec::Hevc => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        };
        match preference {
            EncoderPreference::Software => init_software_mft(width, height, fps, bitrate_kbps),
            EncoderPreference::Hardware => init_hardware_mft(
                src_width,
                src_height,
                width,
                height,
                fps,
                bitrate_kbps,
                target_codec,
                true,
                shared_d3d11,
            ),
            EncoderPreference::Auto => {
                if target_codec == VideoCodec::Hevc {
                    match init_hardware_mft(
                        src_width,
                        src_height,
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                        VideoCodec::Hevc,
                        true,
                        shared_d3d11,
                    ) {
                        Ok(v) => return Ok(v),
                        Err(hevc_err) => {
                            tracing::info!(
                                error = %hevc_err,
                                "Hardware HEVC MFT unavailable, falling back to H.264"
                            );
                        }
                    }
                }
                match init_hardware_mft(
                    src_width,
                    src_height,
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    VideoCodec::H264,
                    true,
                    shared_d3d11,
                ) {
                    Ok(v) => Ok(v),
                    Err(hw_err) => {
                        tracing::info!(error = %hw_err, "Hardware MFT unavailable, using MS_SW_H264_MFT");
                        init_software_mft(width, height, fps, bitrate_kbps)
                    }
                }
            }
        }
    }

    fn init_software_mft(
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
    ) -> Result<(ActiveMft, Vec<u8>), HostError> {
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER).map_err(
                    |e| HostError::Encode(format!("CoCreateInstance(CLSID_MSH264EncoderMFT): {e}")),
                )?;
            configure_mft_types_and_codec(
                transform,
                None,
                width,
                height,
                fps,
                bitrate_kbps,
                VideoCodec::H264,
                false,
                None,
                None,
                None,
                "MS_SW_H264_MFT",
                true,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn init_hardware_mft(
        src_width: u16,
        src_height: u16,
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
        codec: VideoCodec,
        prefer_dxgi_gpu_nv12: bool,
        shared_d3d11: Option<&(ID3D11Device, i64)>,
    ) -> Result<(ActiveMft, Vec<u8>), HostError> {
        let _guard = hw_mft_init_lock().lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let subtype = match codec {
                VideoCodec::Hevc => MFVideoFormat_HEVC,
                _ => MFVideoFormat_H264,
            };
            let out_reg = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_reg),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| HostError::Encode(format!("MFTEnumEx hardware({codec:?}) failed: {e}")))?;

            if count == 0 || activates_ptr.is_null() {
                if !activates_ptr.is_null() {
                    CoTaskMemFree(Some(activates_ptr as *const c_void));
                }
                return Err(HostError::Encode(format!("no hardware {codec:?} MFTs found")));
            }

            let activates = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            // Rank discrete GPU hardware encoders ahead of iGPUs on single-GPU/sysmem paths,
            // while granting a zero-copy bonus to candidates matching `shared_d3d11`'s LUID so
            // hybrid laptops avoid 16 MB GPU->CPU readback + PCIe upload per frame.
            let probe = probe_native_hw_runtimes();
            let hw_adapter_count = count_hardware_dxgi_adapters();
            let mut ranked: Vec<(u32, IMFActivate)> = Vec::with_capacity(activates.len());
            for slot in activates.iter_mut() {
                if let Some(activate) = slot.take() {
                    let vendor = read_activate_string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
                    let friendly = read_activate_string(&activate, &MFT_FRIENDLY_NAME_Attribute)
                        .unwrap_or_default();
                    let base_score = score_hw_mft_candidate(vendor.as_deref(), &friendly, probe);
                    let matches_shared = shared_d3d11.is_some_and(|(_, sluid)| {
                        vendor_attr_matches_luid(vendor.as_deref(), *sluid, hw_adapter_count)
                    });
                    let score = rank_hw_mft_with_shared_match(base_score, matches_shared);
                    ranked.push((score, activate));
                }
            }
            CoTaskMemFree(Some(activates_ptr as *const c_void));
            ranked.sort_by_key(|b| std::cmp::Reverse(b.0));

            let mut last_err =
                HostError::Encode(format!("no hardware {codec:?} MFT could be initialized"));

            for (_score, activate) in ranked {
                match try_activate_hw_mft(
                    &activate,
                    src_width,
                    src_height,
                    width,
                    height,
                    fps,
                    bitrate_kbps,
                    codec,
                    prefer_dxgi_gpu_nv12,
                    shared_d3d11,
                ) {
                    Ok(res) => return Ok(res),
                    Err(e) => {
                        let _ = activate.ShutdownObject();
                        last_err = e;
                    }
                }
            }

            Err(last_err)
        }
    }

    unsafe fn read_activate_string(
        activate: &IMFActivate,
        key: &windows::core::GUID,
    ) -> Option<String> {
        let len = activate.GetStringLength(key).ok()?;
        let mut buf = vec![0u16; (len as usize) + 1];
        activate.GetString(key, &mut buf, None).ok()?;
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    unsafe fn count_hardware_dxgi_adapters() -> usize {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return 0;
        };
        let mut count = 0usize;
        let mut idx = 0u32;
        while let Ok(adapter1) = factory.EnumAdapters1(idx) {
            if let Ok(desc) = adapter1.GetDesc1() {
                // DXGI_ADAPTER_FLAG_SOFTWARE == 2
                if (desc.Flags & 2) == 0 {
                    count += 1;
                }
            }
            idx += 1;
        }
        count
    }

    /// Matches `vendor_attr` against an exact DXGI adapter `target_luid` (supporting same-vendor
    /// dual-GPU machines), falling back to single-hardware-adapter match when `vendor_attr` is
    /// absent/empty.
    unsafe fn vendor_attr_matches_luid(
        vendor_attr: Option<&str>,
        target_luid: i64,
        hw_adapter_count: usize,
    ) -> bool {
        let parsed_vendor = vendor_attr
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .and_then(|s| s.strip_prefix("VEN_").map(str::to_owned))
            .and_then(|hex| u32::from_str_radix(&hex, 16).ok());
        let Some(target_vendor) = parsed_vendor else {
            return hw_adapter_count == 1;
        };
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        let mut idx = 0u32;
        while let Ok(adapter1) = factory.EnumAdapters1(idx) {
            if let Ok(desc) = adapter1.GetDesc1() {
                let luid = ((desc.AdapterLuid.HighPart as i64) << 32)
                    | (desc.AdapterLuid.LowPart as i64);
                if desc.VendorId == target_vendor && luid == target_luid {
                    return true;
                }
            }
            idx += 1;
        }
        false
    }

    unsafe fn find_matching_dxgi_adapter(vendor_attr: Option<&str>) -> Option<IDXGIAdapter> {
        let vendor_str = vendor_attr?;
        let hex_part = vendor_str
            .to_ascii_uppercase()
            .strip_prefix("VEN_")?
            .to_string();
        let target_vendor = u32::from_str_radix(&hex_part, 16).ok()?;
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut idx = 0u32;
        while let Ok(adapter1) = factory.EnumAdapters1(idx) {
            if let Ok(desc) = adapter1.GetDesc1() {
                if desc.VendorId == target_vendor {
                    if let Ok(adapter) = adapter1.cast::<IDXGIAdapter>() {
                        return Some(adapter);
                    }
                }
            }
            idx += 1;
        }
        None
    }

    unsafe fn create_hw_d3d11_device(
        friendly: &str,
        vendor_id: Option<&str>,
    ) -> Result<ID3D11Device, HostError> {
        let mut d3d_dev = None;
        let matched_adapter = find_matching_dxgi_adapter(vendor_id);
        let create_res = if let Some(ref adapter) = matched_adapter {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_dev),
                None,
                None,
            )
        } else {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_dev),
                None,
                None,
            )
        };
        if create_res.is_err() && matched_adapter.is_some() {
            d3d_dev = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_dev),
                None,
                None,
            )
            .map_err(|e| HostError::Encode(format!("D3D11CreateDevice({friendly}) failed: {e}")))?;
        } else {
            create_res
                .map_err(|e| HostError::Encode(format!("D3D11CreateDevice({friendly}) failed: {e}")))?;
        }
        let d3d_dev = d3d_dev.ok_or_else(|| HostError::Encode("D3D11 device None".into()))?;
        if let Ok(mt) = d3d_dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok(d3d_dev)
    }

    unsafe fn query_device_vendor_and_luid(dev: &ID3D11Device) -> Option<(u32, i64)> {
        let dxgi_dev = dev.cast::<IDXGIDevice>().ok()?;
        let adapter = dxgi_dev.GetAdapter().ok()?;
        let desc = adapter.GetDesc().ok()?;
        let luid = ((desc.AdapterLuid.HighPart as i64) << 32) | (desc.AdapterLuid.LowPart as i64);
        Some((desc.VendorId, luid))
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn try_activate_hw_mft(
        activate: &IMFActivate,
        src_width: u16,
        src_height: u16,
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
        codec: VideoCodec,
        prefer_dxgi_gpu_nv12: bool,
        shared_d3d11: Option<&(ID3D11Device, i64)>,
    ) -> Result<(ActiveMft, Vec<u8>), HostError> {
        let friendly = read_activate_string(activate, &MFT_FRIENDLY_NAME_Attribute)
            .unwrap_or_else(|| "unknown HW MFT".into());
        let vendor_id = read_activate_string(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);

        let dxgi_backend_name = match codec {
            VideoCodec::Hevc => "HW_HEVC_DXGI_MFT",
            _ => "HW_H264_DXGI_MFT",
        };
        let sysmem_backend_name = match codec {
            VideoCodec::Hevc => "HW_HEVC_MFT",
            _ => "HW_H264_MFT",
        };

        // Single clean activation of the hardware MFT with its matched D3D11 + DXGI device manager.
        // Hardware MFTs (especially Intel QSV H.264/HEVC) require `MFT_MESSAGE_SET_D3D_MANAGER`
        // even when fed system-memory NV12 buffers. When `prefer_dxgi_gpu_nv12` is true, we also
        // initialize `GpuBgraToNv12` (`ID3D11VideoProcessor`) to feed VRAM surfaces zero-copy;
        // if that fails at init or runtime, `encode()` retries with `prefer_dxgi_gpu_nv12 = false`
        // (keeping the D3D11/DXGI manager attached and using 4-thread parallel BT.709 NV12).
        let transform: IMFTransform = activate
            .ActivateObject()
            .map_err(|e| HostError::Encode(format!("HW ActivateObject({friendly}) failed: {e}")))?;
        let attrs = transform
            .GetAttributes()
            .map_err(|e| HostError::Encode(format!("HW GetAttributes({friendly}) failed: {e}")))?;
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async {
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(|e| {
                    HostError::Encode(format!("MF_TRANSFORM_ASYNC_UNLOCK({friendly}) failed: {e}"))
                })?;
        }

        let d3d_dev = if let Some((sdev, sluid)) = shared_d3d11 {
            let hw_adapter_count = count_hardware_dxgi_adapters();
            let luid_match =
                vendor_attr_matches_luid(vendor_id.as_deref(), *sluid, hw_adapter_count);
            if luid_match {
                sdev.clone()
            } else {
                create_hw_d3d11_device(&friendly, vendor_id.as_deref())?
            }
        } else {
            create_hw_d3d11_device(&friendly, vendor_id.as_deref())?
        };
        let mut reset_token = 0u32;
        let mut dxgi_mgr = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr)
            .map_err(|e| HostError::Encode(format!("MFCreateDXGIDeviceManager failed: {e}")))?;
        let dxgi_mgr =
            dxgi_mgr.ok_or_else(|| HostError::Encode("DXGI device manager None".into()))?;
        dxgi_mgr
            .ResetDevice(&d3d_dev, reset_token)
            .map_err(|e| HostError::Encode(format!("DXGI ResetDevice failed: {e}")))?;

        let mgr_raw = dxgi_mgr.as_raw() as usize;
        let d3d_mgr_ok = match transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_raw) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(
                    %friendly,
                    ?codec,
                    %err,
                    "MFT_MESSAGE_SET_D3D_MANAGER rejected; disabling DXGI GPU NV12 upload"
                );
                false
            }
        };

        let gpu_nv12 = if prefer_dxgi_gpu_nv12 && d3d_mgr_ok {
            match GpuBgraToNv12::new(&d3d_dev, src_width, src_height, width, height, fps) {
                Ok(g) => Some(g),
                Err(e) => {
                    tracing::warn!(
                        %friendly,
                        ?codec,
                        src_width,
                        src_height,
                        width,
                        height,
                        error = %e,
                        "D3D11 VideoProcessor BGRA->NV12 unavailable, using CPU sysmem NV12"
                    );
                    None
                }
            }
        } else {
            None
        };
        let backend_name = if gpu_nv12.is_some() {
            dxgi_backend_name
        } else {
            sysmem_backend_name
        };

        tracing::debug!(
            %friendly,
            ?codec,
            ?vendor_id,
            is_async,
            gpu_nv12 = gpu_nv12.is_some(),
            width,
            height,
            fps,
            "configuring hardware MFT"
        );

        let vendor_upper = vendor_id.as_deref().unwrap_or("").to_ascii_uppercase();
        let friendly_upper = friendly.to_ascii_uppercase();
        let supports_live_bitrate = vendor_upper.contains("10DE")
            || vendor_upper.contains("1002")
            || friendly_upper.contains("NVIDIA")
            || friendly_upper.contains("AMD")
            || friendly_upper.contains("AMF");

        configure_mft_types_and_codec(
            transform,
            Some(activate.clone()),
            width,
            height,
            fps,
            bitrate_kbps,
            codec,
            is_async,
            gpu_nv12,
            Some(d3d_dev),
            Some(dxgi_mgr),
            backend_name,
            supports_live_bitrate,
        )
        .map_err(|e| HostError::Encode(format!("{friendly}: {e}")))
    }

    fn candidate_fps_list(requested_fps: u8, is_software: bool) -> Vec<u8> {
        let mut list = Vec::with_capacity(4);
        let initial = if is_software {
            requested_fps.clamp(1, 60)
        } else {
            requested_fps.clamp(1, 240)
        };
        list.push(initial);
        for fallback in [120u8, 60u8, 30u8] {
            if fallback < initial && !list.contains(&fallback) {
                list.push(fallback);
            }
        }
        list
    }

    unsafe fn apply_low_latency_codec_api(
        api: &ICodecAPI,
        codec: VideoCodec,
        bitrate_kbps: u32,
        fps: u8,
        vbv_bytes: u32,
        post_output_type: bool,
        backend_name: &str,
    ) {
        let mean_bps = bitrate_kbps.saturating_mul(1000);
        let stage = if post_output_type { "post" } else { "pre" };
        let set_u32 = |name: &str, key: &windows::core::GUID, val: u32| -> bool {
            match api.SetValue(key, &VARIANT::from(val)) {
                Ok(()) => true,
                Err(err) => {
                    tracing::debug!(backend = backend_name, stage, prop = name, val, %err, "ICodecAPI SetValue ignored");
                    false
                }
            }
        };
        let used_vbr = set_u32(
            "RateControlMode(PeakConstrainedVBR)",
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
        ) || set_u32(
            "RateControlMode(LowDelayVBR)",
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
        );
        if !used_vbr {
            set_u32(
                "RateControlMode(CBR)",
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
            );
        } else {
            let max_bps = mean_bps.saturating_mul(5) / 4;
            set_u32("MaxBitRate", &CODECAPI_AVEncCommonMaxBitRate, max_bps);
        }
        set_u32("MeanBitRate", &CODECAPI_AVEncCommonMeanBitRate, mean_bps);
        set_u32("BufferSize", &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
        set_u32("QualityVsSpeed", &CODECAPI_AVEncCommonQualityVsSpeed, 50);
        let (min_qp, max_qp) = compute_mft_qp_bounds(bitrate_kbps);
        set_u32("MinQP", &CODECAPI_AVEncVideoMinQP, min_qp);
        set_u32("MaxQP", &CODECAPI_AVEncVideoMaxQP, max_qp);
        set_u32("DefaultBPictureCount", &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        if let Err(err) = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true)) {
            tracing::debug!(backend = backend_name, stage, prop = "AVLowLatencyMode", %err, "ICodecAPI SetValue ignored");
        }
        set_u32("AVScenarioInfo", &CODECAPI_AVScenarioInfo, eAVScenarioInfo_DisplayRemoting.0 as u32);
        set_u32("MaxNumRefFrame", &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
        if codec == VideoCodec::H264 {
            if let Err(err) = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &VARIANT::from(true)) {
                tracing::debug!(backend = backend_name, stage, prop = "H264CABACEnable", %err, "ICodecAPI SetValue ignored");
            }
        }
        // Set long GOP (capped <= 30_000) both pre- and post-SetOutputType so drivers never
        // fall back to short 1-2s IDRs or overflow u16 GOP fields at 240fps.
        let gop = compute_mft_gop_size(fps);
        set_u32("MPVGOPSize", &CODECAPI_AVEncMPVGOPSize, gop);
        set_u32("MaxKeyframeDistance", &CODECAPI_AVEncVideoMaxKeyframeDistance, gop);
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn configure_mft_types_and_codec(
        transform: IMFTransform,
        activate: Option<IMFActivate>,
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u32,
        codec: VideoCodec,
        is_async: bool,
        gpu_nv12: Option<GpuBgraToNv12>,
        d3d_device: Option<ID3D11Device>,
        dxgi_mgr: Option<IMFDXGIDeviceManager>,
        backend_name: &'static str,
        supports_live_bitrate: bool,
    ) -> Result<(ActiveMft, Vec<u8>), HostError> {
        let frame_size = ((width as u64) << 32) | (height as u64);
        let par = (1u64 << 32) | 1u64;
        let is_software = backend_name == "MS_SW_H264_MFT";
        let fps_candidates = candidate_fps_list(fps, is_software);
        // Prefer H.264 High before Main (better compression efficiency & sharper text);
        //SPS VUI reorder check logs/verifies zero-reorder low-latency DPB below.
        let profiles: Vec<Option<u32>> = match codec {
            VideoCodec::Hevc => vec![Some(eAVEncH265VProfile_Main_420_8.0 as u32), None],
            _ => vec![
                Some(eAVEncH264VProfile_High.0 as u32),
                Some(eAVEncH264VProfile_Main.0 as u32),
                Some(eAVEncH264VProfile_Base.0 as u32),
                None,
            ],
        };

        let init_vbv_bytes = compute_vbv_bytes_for_dims(bitrate_kbps, fps, width, height);
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        if let Some(ref api) = codec_api {
            apply_low_latency_codec_api(api, codec, bitrate_kbps, fps, init_vbv_bytes, false, backend_name);
        }

        let mut negotiated_fps = None;
        let mut last_out_err: Option<windows::core::Error> = None;
        'fps_loop: for &cand_fps in &fps_candidates {
            let frame_rate = ((cand_fps as u64) << 32) | 1u64;
            for &profile in &profiles {
                let out_type = build_video_output_type(
                    codec,
                    frame_size,
                    frame_rate,
                    par,
                    bitrate_kbps,
                    profile,
                )?;
                match transform.SetOutputType(0, &out_type, 0) {
                    Ok(()) => {
                        negotiated_fps = Some(cand_fps);
                        break 'fps_loop;
                    }
                    Err(e) => {
                        last_out_err = Some(e);
                    }
                }
            }
        }
        let effective_fps = match negotiated_fps {
            Some(f) => f,
            None => {
                let err_msg = last_out_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "unknown error".into());
                return Err(HostError::Encode(format!(
                    "SetOutputType({codec:?} {width}x{height}@{fps}fps) failed: {err_msg}"
                )));
            }
        };
        let frame_rate = ((effective_fps as u64) << 32) | 1u64;
        let effective_vbv_bytes =
            compute_vbv_bytes_for_dims(bitrate_kbps, effective_fps, width, height);
        if let Some(ref api) = codec_api {
            // Re-assert RC/VBV/low-latency after SetOutputType because QSV and MS SW MFT can reset
            // pre-negotiated properties from MF_MT_AVG_BITRATE during SetOutputType.
            apply_low_latency_codec_api(
                api,
                codec,
                bitrate_kbps,
                effective_fps,
                effective_vbv_bytes,
                true,
                backend_name,
            );
        }

        let in_type = build_nv12_input_type(frame_size, frame_rate, par)?;
        if transform.SetInputType(0, &in_type, 0).is_err() {
            // Enumerate available NV12 input type if strict synthesized type was rejected
            let mut set_ok = false;
            for idx in 0..16u32 {
                let Ok(cand) = transform.GetInputAvailableType(0, idx) else {
                    break;
                };
                if let Ok(sub) = cand.GetGUID(&MF_MT_SUBTYPE) {
                    if sub == MFVideoFormat_NV12 {
                        let _ = cand.SetUINT64(&MF_MT_FRAME_SIZE, frame_size);
                        let _ = cand.SetUINT64(&MF_MT_FRAME_RATE, frame_rate);
                        let _ = cand.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par);
                        if transform.SetInputType(0, &cand, 0).is_ok() {
                            set_ok = true;
                            break;
                        }
                    }
                }
            }
            if !set_ok {
                return Err(HostError::Encode("SetInputType(NV12) failed".into()));
            }
        }

        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| HostError::Encode(format!("MFT BEGIN_STREAMING failed: {e}")))?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| HostError::Encode(format!("MFT START_OF_STREAM failed: {e}")))?;

        let stream_info = transform
            .GetOutputStreamInfo(0)
            .map_err(|e| HostError::Encode(format!("GetOutputStreamInfo failed: {e}")))?;
        let provides_samples = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32)
            != 0;

        let mut extradata = Vec::new();
        if let Ok(actual_out) = transform.GetOutputCurrentType(0) {
            extract_sequence_header(&actual_out, codec, &mut extradata);
        }
        if codec == VideoCodec::Hevc && !extradata.is_empty() {
            if let Some(reorder) = inspect_hevc_sps_reorder_pics(&extradata) {
                if reorder > 0 {
                    return Err(HostError::Encode(format!(
                        "HEVC encoder reported sps_max_num_reorder_pics={reorder} > 0 (unsafe DPB latency)"
                    )));
                }
            }
        }

        let async_waiter = if is_async {
            let eg = transform
                .cast::<IMFMediaEventGenerator>()
                .map_err(|e| HostError::Encode(format!("IMFMediaEventGenerator cast failed: {e}")))?;
            Some(AsyncMftWaiter::new(eg))
        } else {
            None
        };

        Ok((
            ActiveMft {
                transform,
                activate,
                codec_api,
                async_waiter,
                gpu_nv12,
                adapter_luid: d3d_device
                    .as_ref()
                    .and_then(|d| query_device_vendor_and_luid(d).map(|(_, l)| l)),
                _d3d_device: d3d_device,
                _dxgi_mgr: dxgi_mgr,
                codec,
                is_async,
                pending_need_inputs: 0,
                provides_samples,
                out_cb_size: stream_info.cbSize,
                effective_fps,
                last_vbv_bytes: effective_vbv_bytes,
                vbv_live_supported: true,
                supports_live_bitrate,
                backend_name,
            },
            extradata,
        ))
    }

    unsafe fn build_video_output_type(
        codec: VideoCodec,
        frame_size: u64,
        frame_rate: u64,
        par: u64,
        bitrate_kbps: u32,
        profile: Option<u32>,
    ) -> Result<IMFMediaType, HostError> {
        let subtype = match codec {
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            _ => MFVideoFormat_H264,
        };
        let mt = MFCreateMediaType()
            .map_err(|e| HostError::Encode(format!("MFCreateMediaType failed: {e}")))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| HostError::Encode(format!("SetGUID major failed: {e}")))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|e| HostError::Encode(format!("SetGUID({codec:?}) failed: {e}")))?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps.saturating_mul(1000))
            .map_err(|e| HostError::Encode(format!("SetUINT32 bitrate failed: {e}")))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| HostError::Encode(format!("SetUINT32 interlace failed: {e}")))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| HostError::Encode(format!("SetUINT64 frame_size failed: {e}")))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| HostError::Encode(format!("SetUINT64 frame_rate failed: {e}")))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
            .map_err(|e| HostError::Encode(format!("SetUINT64 par failed: {e}")))?;
        if let Some(p) = profile {
            let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, p);
        }
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        Ok(mt)
    }

    unsafe fn build_nv12_input_type(
        frame_size: u64,
        frame_rate: u64,
        par: u64,
    ) -> Result<IMFMediaType, HostError> {
        let mt = MFCreateMediaType()
            .map_err(|e| HostError::Encode(format!("MFCreateMediaType failed: {e}")))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| HostError::Encode(format!("SetGUID major failed: {e}")))?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| HostError::Encode(format!("SetGUID NV12 failed: {e}")))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| HostError::Encode(format!("SetUINT32 interlace failed: {e}")))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|e| HostError::Encode(format!("SetUINT64 frame_size failed: {e}")))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(|e| HostError::Encode(format!("SetUINT64 frame_rate failed: {e}")))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
            .map_err(|e| HostError::Encode(format!("SetUINT64 par failed: {e}")))?;
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        Ok(mt)
    }

    unsafe fn extract_sequence_header(
        mt: &IMFMediaType,
        codec: VideoCodec,
        out_extradata: &mut Vec<u8>,
    ) {
        if let Ok(len) = mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
            if len > 0 && len < 65536 {
                let mut buf = vec![0u8; len as usize];
                if mt
                    .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)
                    .is_ok()
                {
                    let mut tmp = Vec::new();
                    let _ = parse_and_normalize_for_codec(codec, &buf, false, &mut tmp);
                    if !tmp.is_empty() {
                        *out_extradata = tmp;
                    } else {
                        *out_extradata = buf;
                    }
                }
            }
        }
    }

    unsafe fn create_nv12_sample(
        nv12: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<IMFSample, HostError> {
        let sample = MFCreateSample()
            .map_err(|e| HostError::Encode(format!("MFCreateSample failed: {e}")))?;
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(nv12.len() as u32)
            .map_err(|e| HostError::Encode(format!("MFCreateMemoryBuffer failed: {e}")))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buffer
            .Lock(&mut ptr, None, None)
            .map_err(|e| HostError::Encode(format!("input buffer Lock failed: {e}")))?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
        buffer
            .Unlock()
            .map_err(|e| HostError::Encode(format!("input buffer Unlock failed: {e}")))?;
        buffer
            .SetCurrentLength(nv12.len() as u32)
            .map_err(|e| HostError::Encode(format!("SetCurrentLength failed: {e}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| HostError::Encode(format!("AddBuffer failed: {e}")))?;
        sample
            .SetSampleTime(pts_100ns)
            .map_err(|e| HostError::Encode(format!("SetSampleTime failed: {e}")))?;
        sample
            .SetSampleDuration(duration_100ns)
            .map_err(|e| HostError::Encode(format!("SetSampleDuration failed: {e}")))?;
        Ok(sample)
    }

    type MftOutputSample = (Vec<u8>, bool, Option<Vec<u8>>);

    enum PullOutcome {
        Sample(MftOutputSample),
        /// Async MFT returned `MF_E_TRANSFORM_STREAM_CHANGE` and renegotiated output type;
        /// per Media Foundation async MFT rules, caller must return to the event loop and await
        /// the next `METransformHaveOutput` instead of calling `ProcessOutput` again immediately.
        StreamChanged(Option<Vec<u8>>),
    }

    enum AsyncEncodeOutcome {
        Output {
            sample: MftOutputSample,
            fed_input: bool,
        },
        /// Async HW MFT emitted a follow-up `METransformNeedInput` after `fed_input == true`
        /// (multi-frame startup prefill buffer) instead of `METransformHaveOutput`.
        NeedMoreInput {
            stream_extradata: Option<Vec<u8>>,
        },
    }

    unsafe fn encode_sync_sample(
        mft: &mut ActiveMft,
        in_sample: &IMFSample,
        width: u16,
        height: u16,
    ) -> Result<MftOutputSample, HostError> {
        mft.transform
            .ProcessInput(0, in_sample, 0)
            .map_err(|e| HostError::Encode(format!("ProcessInput failed: {e}")))?;
        match pull_output_sample(mft, width, height)? {
            PullOutcome::Sample(out) => Ok(out),
            PullOutcome::StreamChanged(_) => Err(HostError::Encode(
                "unexpected async StreamChanged outcome in sync MFT".into(),
            )),
        }
    }

    unsafe fn encode_async_sample(
        mft: &mut ActiveMft,
        in_sample: &IMFSample,
        width: u16,
        height: u16,
    ) -> Result<AsyncEncodeOutcome, HostError> {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut fed_input = false;
        let mut non_output_events = 0u32;
        let mut pending_stream_extradata: Option<Vec<u8>> = None;

        if mft.pending_need_inputs > 0 {
            mft.pending_need_inputs -= 1;
            mft.transform
                .ProcessInput(0, in_sample, 0)
                .map_err(|e| HostError::Encode(format!("async ProcessInput failed: {e}")))?;
            fed_input = true;
        }

        loop {
            if Instant::now() >= deadline || non_output_events >= 64 {
                return Err(HostError::Encode(
                    "async MFT timed out waiting for METransformHaveOutput".into(),
                ));
            }
            let ev_type = {
                let waiter = mft
                    .async_waiter
                    .as_ref()
                    .ok_or_else(|| HostError::Encode("async MFT missing event waiter".into()))?;
                waiter.next_event(deadline)?
            };
            if ev_type == METransformNeedInput.0 as u32 {
                if fed_input {
                    mft.pending_need_inputs = mft.pending_need_inputs.saturating_add(1);
                    return Ok(AsyncEncodeOutcome::NeedMoreInput {
                        stream_extradata: pending_stream_extradata,
                    });
                } else {
                    mft.transform
                        .ProcessInput(0, in_sample, 0)
                        .map_err(|e| HostError::Encode(format!("async ProcessInput failed: {e}")))?;
                    fed_input = true;
                }
            } else if ev_type == METransformHaveOutput.0 as u32 {
                match pull_output_sample(mft, width, height)? {
                    PullOutcome::Sample((bytes, clean_point, mut ext)) => {
                        if ext.is_none() {
                            ext = pending_stream_extradata.take();
                        }
                        // Return `fed_input` so the caller preserves the reference bitstream
                        // without advancing `pts_100ns` or losing `need_idr` if buffered output
                        // drained first.
                        return Ok(AsyncEncodeOutcome::Output {
                            sample: (bytes, clean_point, ext),
                            fed_input,
                        });
                    }
                    PullOutcome::StreamChanged(ext) => {
                        if ext.is_some() {
                            pending_stream_extradata = ext;
                        }
                        non_output_events += 1;
                    }
                }
            } else {
                non_output_events += 1;
            }
        }
    }

    unsafe fn pull_output_sample(
        mft: &mut ActiveMft,
        width: u16,
        height: u16,
    ) -> Result<PullOutcome, HostError> {
        let mut cap = ((width as u32) * (height as u32) * 3 / 2)
            .max(512 * 1024)
            .max(mft.out_cb_size);
        let mut stream_extradata: Option<Vec<u8>> = None;
        for _attempt in 0..8 {
            let prealloc = if mft.provides_samples {
                None
            } else {
                let s = MFCreateSample()
                    .map_err(|e| HostError::Encode(format!("out MFCreateSample failed: {e}")))?;
                let b = MFCreateMemoryBuffer(cap)
                    .map_err(|e| HostError::Encode(format!("out MFCreateMemoryBuffer failed: {e}")))?;
                s.AddBuffer(&b)
                    .map_err(|e| HostError::Encode(format!("out AddBuffer failed: {e}")))?;
                Some(s)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(prealloc),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let res = mft
                .transform
                .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);

            let out_sample = ManuallyDrop::into_inner(out_buf.pSample);
            let _out_events = ManuallyDrop::into_inner(out_buf.pEvents);

            match res {
                Ok(()) => {
                    let Some(sample) = out_sample else {
                        return Err(HostError::Encode("ProcessOutput returned None sample".into()));
                    };
                    let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                    let buf = sample
                        .ConvertToContiguousBuffer()
                        .map_err(|e| HostError::Encode(format!("ConvertToContiguousBuffer failed: {e}")))?;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len: u32 = 0;
                    buf.Lock(&mut ptr, None, Some(&mut cur_len))
                        .map_err(|e| HostError::Encode(format!("output buffer Lock failed: {e}")))?;
                    let bytes = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                    let _ = buf.Unlock();
                    return Ok(PullOutcome::Sample((bytes, clean_point, stream_extradata)));
                }
                Err(e) if e.code() == MF_E_BUFFERTOOSMALL => {
                    if let Ok(info) = mft.transform.GetOutputStreamInfo(0) {
                        mft.out_cb_size = info.cbSize;
                        cap = cap.saturating_mul(2).max(info.cbSize);
                    } else {
                        cap = cap.saturating_mul(2);
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let new_out = mft
                        .transform
                        .GetOutputAvailableType(0, 0)
                        .map_err(|err| HostError::Encode(format!("GetOutputAvailableType failed: {err}")))?;
                    mft.transform
                        .SetOutputType(0, &new_out, 0)
                        .map_err(|err| HostError::Encode(format!("SetOutputType after stream change failed: {err}")))?;
                    let mut ext = Vec::new();
                    extract_sequence_header(&new_out, mft.codec, &mut ext);
                    if ext.is_empty() {
                        if let Ok(actual_out) = mft.transform.GetOutputCurrentType(0) {
                            extract_sequence_header(&actual_out, mft.codec, &mut ext);
                        }
                    }
                    if !ext.is_empty() {
                        stream_extradata = Some(ext);
                    }
                    if let Ok(info) = mft.transform.GetOutputStreamInfo(0) {
                        mft.provides_samples = (info.dwFlags
                            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                                as u32)
                            != 0;
                        mft.out_cb_size = info.cbSize;
                        cap = cap.max(info.cbSize);
                    }
                    // WIN-05: Async MFT consumes its single METransformHaveOutput token on
                    // MF_E_TRANSFORM_STREAM_CHANGE; caller must wait for the next
                    // METransformHaveOutput instead of immediately re-calling ProcessOutput.
                    if mft.is_async {
                        return Ok(PullOutcome::StreamChanged(stream_extradata));
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Err(HostError::Encode(
                        "MFT requested more input unexpectedly in 1:1 low-latency mode".into(),
                    ));
                }
                Err(e) => {
                    return Err(HostError::Encode(format!("ProcessOutput failed: {e}")));
                }
            }
        }
        Err(HostError::Encode(
            "MFT exceeded stream-change negotiation retries".into(),
        ))
    }
}

#[cfg(windows)]
pub use win_impl::MfH264Encoder;

#[cfg(not(windows))]
pub struct MfH264Encoder;

#[cfg(not(windows))]
impl MfH264Encoder {
    pub fn new(
        _width: u16,
        _height: u16,
        _fps: u8,
        _bitrate_kbps: u32,
        _preference: crate::config::EncoderPreference,
    ) -> Result<Self, HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }

    pub fn new_with_codec(
        _width: u16,
        _height: u16,
        _fps: u8,
        _bitrate_kbps: u32,
        _preference: crate::config::EncoderPreference,
        _codec: VideoCodec,
    ) -> Result<Self, HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_src_size_and_codec(
        _src_width: u16,
        _src_height: u16,
        _width: u16,
        _height: u16,
        _fps: u8,
        _bitrate_kbps: u32,
        _preference: crate::config::EncoderPreference,
        _codec: VideoCodec,
    ) -> Result<Self, HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }

    pub fn set_pacing_fps(&mut self, _pacing_fps: u8) {}

    pub fn has_idr_pending_in_pipeline(&self) -> bool {
        false
    }

    pub fn supports_reliable_live_bitrate(&self) -> bool {
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reconfigure_with_src_and_codec(
        &mut self,
        _src_width: u16,
        _src_height: u16,
        _width: u16,
        _height: u16,
        _fps: u8,
        _bitrate_kbps: u32,
        _codec: VideoCodec,
    ) -> Result<(), HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }
}

#[cfg(not(windows))]
impl VideoEncoder for MfH264Encoder {
    fn backend_name(&self) -> &'static str {
        "MfH264Encoder"
    }
    fn dimensions(&self) -> (u16, u16) {
        (0, 0)
    }
    fn fps(&self) -> u8 {
        60
    }
    fn extradata(&self) -> &[u8] {
        &[]
    }
    fn encode(&mut self, _frame: &CapturedFrame, _force_idr: bool) -> Result<EncodedFrame, HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }
    fn set_bitrate(&mut self, _kbps: u32) -> Result<(), HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }
    fn force_idr(&mut self) -> Result<(), HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }
    fn reconfigure(&mut self, _w: u16, _h: u16, _fps: u8, _kbps: u32) -> Result<(), HostError> {
        Err(HostError::Encode("MfH264Encoder requires Windows".into()))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::capture::MockCapturer;
    use crate::config::EncoderPreference;

    #[test]
    fn mf_h264_software_mft_encodes_annex_b_sps_pps_idr_p_and_force_idr() {
        let mut cap = MockCapturer::new(640, 360, 30).unwrap();
        let mut enc =
            MfH264Encoder::new(640, 360, 30, 4000, EncoderPreference::Software).unwrap();

        let ext = enc.extradata().to_vec();
        assert!(
            ext.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]),
            "extradata must contain SPS (0x67)"
        );
        assert!(
            ext.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]),
            "extradata must contain PPS (0x68)"
        );

        let f1 = cap.capture_at_timestamp(1_000_000).unwrap();
        let e1 = enc.encode(&f1, false).unwrap();
        assert!(e1.is_idr);
        assert!(
            e1.data.starts_with(&[0, 0, 0, 1, 0x65]),
            "IDR frame must start with 00 00 00 01 65"
        );

        let f2 = cap.capture_at_timestamp(1_033_333).unwrap();
        let e2 = enc.encode(&f2, false).unwrap();
        assert!(!e2.is_idr);
        assert!(e2.data.starts_with(&[0, 0, 0, 1]));

        enc.set_bitrate(2000).unwrap();
        let f3 = cap.capture_at_timestamp(1_066_666).unwrap();
        let e3 = enc.encode(&f3, false).unwrap();
        assert!(!e3.is_idr);

        enc.force_idr().unwrap();
        let f4 = cap.capture_at_timestamp(1_100_000).unwrap();
        let e4 = enc.encode(&f4, false).unwrap();
        assert!(e4.is_idr);
        assert!(e4.data.starts_with(&[0, 0, 0, 1, 0x65]));
    }

    #[test]
    fn mf_h264_auto_mode_handles_hw_or_sw_fallback_cleanly() {
        let mut cap = MockCapturer::new(640, 360, 30).unwrap();
        let mut enc = MfH264Encoder::new(640, 360, 30, 4000, EncoderPreference::Auto).unwrap();
        let f1 = cap.capture_at_timestamp(1_000_000).unwrap();
        let e1 = enc.encode(&f1, true).unwrap();
        assert!(e1.is_idr);
        assert!(e1.data.starts_with(&[0, 0, 0, 1, 0x65]));
        assert!(enc.extradata().windows(5).any(|w| w == [0, 0, 0, 1, 0x67]));
        assert!(enc.extradata().windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));

        let f2 = cap.capture_at_timestamp(1_033_333).unwrap();
        let e2 = enc.encode(&f2, false).unwrap();
        assert!(!e2.is_idr);
        assert!(e2.data.starts_with(&[0, 0, 0, 1]));
    }

    #[test]
    fn mf_h264_reconfigure_emits_fresh_extradata_on_next_frame() {
        let mut cap640 = MockCapturer::new(640, 360, 30).unwrap();
        let mut cap320 = MockCapturer::new(320, 180, 30).unwrap();
        let mut enc =
            MfH264Encoder::new(640, 360, 30, 4000, EncoderPreference::Software).unwrap();

        let f0 = cap640.capture_at_timestamp(1_000_000).unwrap();
        let e0 = enc.encode(&f0, false).unwrap();
        assert!(e0.is_idr);
        assert!(
            e0.sps_pps_extradata.is_some(),
            "initial frame must emit extradata"
        );

        let f1 = cap640.capture_at_timestamp(1_033_333).unwrap();
        let e1 = enc.encode(&f1, false).unwrap();
        assert!(!e1.is_idr);
        assert!(e1.sps_pps_extradata.is_none());

        // Resolution switch 640x360 -> 320x180
        let f2 = cap320.capture_at_timestamp(1_066_666).unwrap();
        let e2 = enc.encode(&f2, false).unwrap();
        assert!(e2.is_idr);
        let ext_320 = e2
            .sps_pps_extradata
            .expect("resolution reconfigure must emit sps_pps_extradata on next frame");
        assert!(ext_320.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]));
        assert!(ext_320.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));

        // FPS-only reconfigure 30 -> 60
        enc.reconfigure(320, 180, 60, 4000).unwrap();
        assert_eq!(enc.fps(), 60);
        let f3 = cap320.capture_at_timestamp(1_083_333).unwrap();
        let e3 = enc.encode(&f3, false).unwrap();
        assert!(e3.is_idr);
        assert!(
            e3.sps_pps_extradata.is_some(),
            "FPS-only reconfigure must emit sps_pps_extradata on next frame"
        );
    }

    #[test]
    fn mf_h264_720p_software_encode_succeeds() {
        let mut cap = MockCapturer::new(1280, 720, 60).unwrap();
        let mut enc =
            MfH264Encoder::new(1280, 720, 60, 8000, EncoderPreference::Software).unwrap();
        let f1 = cap.capture_at_timestamp(1_000_000).unwrap();
        let e1 = enc.encode(&f1, true).unwrap();
        assert!(e1.is_idr);
        assert!(e1.data.starts_with(&[0, 0, 0, 1, 0x65]));
        let f2 = cap.capture_at_timestamp(1_016_666).unwrap();
        let e2 = enc.encode(&f2, false).unwrap();
        assert!(e2.data.starts_with(&[0, 0, 0, 1]));
    }

    #[test]
    fn mf_h264_2560x1600_high_refresh_negotiates_and_encodes_cleanly() {
        let mut cap = MockCapturer::new(2560, 1600, 30).unwrap();
        // Even if caller passes a 240Hz panel refresh rate on a 2560x1600 display,
        // MfH264Encoder must negotiate a supported H.264 frame rate instead of failing.
        let mut enc =
            MfH264Encoder::new(2560, 1600, 240, 6000, EncoderPreference::Auto).unwrap();
        let f1 = cap.capture_at_timestamp(1_000_000).unwrap();
        let e1 = enc.encode(&f1, true).unwrap();
        assert!(e1.is_idr);
        assert!(e1.data.starts_with(&[0, 0, 0, 1, 0x65]));
        assert!(enc.extradata().windows(5).any(|w| w == [0, 0, 0, 1, 0x67]));
        assert!(enc.extradata().windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));

        let f2 = cap.capture_at_timestamp(1_033_333).unwrap();
        let e2 = enc.encode(&f2, false).unwrap();
        assert!(e2.data.starts_with(&[0, 0, 0, 1]));
        assert!(enc.fps() <= 120);
    }

    #[test]
    fn parse_hevc_annex_b_extracts_vps_sps_pps_strips_aud_and_detects_idr() {
        // AUD (35 -> 0x46 0x01), VPS (32 -> 0x40 0x01), SPS (33 -> 0x42 0x01),
        // PPS (34 -> 0x44 0x01), IDR_W_RADL (19 -> 0x26 0x01)
        let raw = vec![
            0, 0, 0, 1, 0x46, 0x01, 0x50,
            0, 0, 1, 0x40, 0x01, 0xAA, 0xBB,
            0, 0, 1, 0x42, 0x01, 0xCC, 0xDD,
            0, 0, 0, 1, 0x44, 0x01, 0xEE,
            0, 0, 0, 1, 0x26, 0x01, 0x99, 0x88,
        ];
        let mut cached = Vec::new();
        let parsed = parse_and_normalize_hevc_annex_b(&raw, false, &mut cached);
        assert!(parsed.is_idr);
        let ext = parsed.sps_pps_extradata.expect("must emit VPS+SPS+PPS extradata");
        assert_eq!(
            ext,
            vec![
                0, 0, 0, 1, 0x40, 0x01, 0xAA, 0xBB,
                0, 0, 0, 1, 0x42, 0x01, 0xCC, 0xDD,
                0, 0, 0, 1, 0x44, 0x01, 0xEE,
            ]
        );
        // Output payload must strip AUD + VPS/SPS/PPS and keep IDR intact
        assert_eq!(parsed.data, vec![0, 0, 0, 1, 0x26, 0x01, 0x99, 0x88]);
    }

    #[test]
    fn mf_hevc_auto_mode_encodes_hevc_or_falls_back_cleanly() {
        let mut cap = MockCapturer::new(1280, 720, 60).unwrap();
        let mut enc = MfH264Encoder::new_with_codec(
            1280,
            720,
            60,
            8000,
            EncoderPreference::Auto,
            VideoCodec::Hevc,
        )
        .unwrap();
        let f1 = cap.capture_at_timestamp(1_000_000).unwrap();
        let e1 = enc.encode(&f1, true).unwrap();
        assert!(e1.is_idr);
        assert!(e1.data.starts_with(&[0, 0, 0, 1]));
        assert!(!enc.extradata().is_empty());

        let f2 = cap.capture_at_timestamp(1_016_666).unwrap();
        let e2 = enc.encode(&f2, false).unwrap();
        assert!(e2.data.starts_with(&[0, 0, 0, 1]));

        // Live codec switch HEVC -> H.264 must succeed cleanly and emit fresh H.264 extradata!
        enc.reconfigure_with_codec(1280, 720, 60, 8000, VideoCodec::H264)
            .unwrap();
        assert_eq!(enc.codec(), VideoCodec::H264);
        let f3 = cap.capture_at_timestamp(1_033_333).unwrap();
        let e3 = enc.encode(&f3, true).unwrap();
        assert!(e3.is_idr);
        assert!(e3.sps_pps_extradata.is_some());
    }

    #[test]
    fn mf_h264_dual_dim_gpu_nv12_scaling_and_runtime_source_resize() {
        // Simulates WAN relay downscale: 1280x720 -> 800x450, then runtime source change
        // 1920x1080 -> 800x450 while WAN encode target stays constant (800x450).
        let mut cap_720 = MockCapturer::new(1280, 720, 60).unwrap();
        let mut cap_1080 = MockCapturer::new(1920, 1080, 60).unwrap();
        let mut enc =
            MfH264Encoder::new(800, 450, 60, 4500, EncoderPreference::Auto).unwrap();

        let f1 = cap_720.capture_at_timestamp(1_000_000).unwrap();
        let e1 = enc.encode_to_size(&f1, 800, 450, true).unwrap();
        assert!(e1.is_idr);
        if let Some(dims) = enc.gpu_nv12_dims() {
            assert_eq!(dims, (1280, 720, 800, 450));
        }

        // Runtime capture resolution change with constant WAN target (800x450)
        let f2 = cap_1080.capture_at_timestamp(1_016_666).unwrap();
        let e2 = enc.encode_to_size(&f2, 800, 450, false).unwrap();
        assert!(!e2.data.is_empty());
        if let Some(dims) = enc.gpu_nv12_dims() {
            assert_eq!(dims, (1920, 1080, 800, 450));
        }
    }

    #[test]
    fn mf_rate_control_and_idr_pipeline_helpers_prevent_spikes_and_double_idr() {
        // 60fps base dur = 166_666 (16.66ms); 200ms idle delta must clamp to 2*base (333_332).
        let base60 = 10_000_000i64 / 60;
        assert_eq!(clamp_mft_frame_duration_100ns(None, 60), base60);
        assert_eq!(clamp_mft_frame_duration_100ns(Some(2_000_000), 60), base60 * 2);
        assert_eq!(clamp_mft_frame_duration_100ns(Some(1_000), 60), base60);

        // Low-bitrate WAN gets generous MaxQP so RC hits target cleanly.
        assert_eq!(compute_mft_qp_bounds(800), (18, 50));
        assert_eq!(compute_mft_qp_bounds(3_000), (18, 46));
        assert_eq!(compute_mft_qp_bounds(16_000), (18, 42));

        // 240fps GOP must never overflow u16::MAX.
        assert_eq!(compute_mft_gop_size(240), 30_000);
        assert_eq!(compute_mft_gop_size(60), 18_000);

        // Async 1-frame-pipelined MFT: ForceKeyFrame fed on N returning P-frame N-1 must NOT
        // re-arm ForceKeyFrame on N+1 (no double-IDR), and clears once IDR emerges.
        assert_eq!(advance_idr_pipeline_state(true, true, true, false, 0), (false, 1));
        assert_eq!(advance_idr_pipeline_state(true, false, true, true, 1), (false, 0));
        // If driver drops ForceKeyFrame after 2 follow-up inputs, re-arm once.
        assert_eq!(advance_idr_pipeline_state(true, false, true, false, 1), (false, 2));
        assert_eq!(advance_idr_pipeline_state(true, false, true, false, 2), (true, 0));
        // Undrained call (fed_input=false) keeps ForceKeyFrame armed.
        assert_eq!(advance_idr_pipeline_state(true, true, false, false, 0), (true, 0));

        assert!(is_hevc_reorder_rejection(&HostError::Encode(
            "HEVC encoder lazily reported sps_max_num_reorder_pics=Some(1) > 0".into()
        )));
        assert!(!is_hevc_reorder_rejection(&HostError::Encode("timeout".into())));
        assert!(rank_hw_mft_with_shared_match(100, true) > rank_hw_mft_with_shared_match(320, false));
    }
}
