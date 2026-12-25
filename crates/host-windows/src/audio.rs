//! Windows WASAPI loopback audio capture and pure-Rust Opus encoder (`48 kHz` stereo, 20 ms).
//!
//! Automatically suppresses sustained silence (0 kbps when desktop audio is idle) and recovers
//! cleanly when the default Windows render endpoint changes (e.g. headphones plugged in).

use opus_pure::{Application, OpusEncoder, MAX_PACKET_BYTES};

use crate::error::HostError;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
pub const AUDIO_FRAME_SAMPLES_PER_CH: usize = 960; // 20 ms @ 48 kHz
pub const AUDIO_BITRATE_BPS: i32 = 96_000;
pub const SILENCE_PEAK_THRESHOLD: f32 = 1e-4;
pub const SILENCE_HOLD_FRAMES: u32 = 20; // 400 ms tail before silence gating

/// Converts interleaved `i16` PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn pcm_i16_to_f32(input: &[i16], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(input.len());
    const SCALE: f32 = 1.0 / 32768.0;
    for &s in input {
        out.push(s as f32 * SCALE);
    }
}

/// Downmixes a single interleaved `f32` frame of `src_channels` to stereo `[-1.0, 1.0]`.
#[inline]
fn downmix_frame_to_stereo(frame: &[f32], src_channels: usize) -> (f32, f32) {
    match src_channels {
        1 => (frame[0], frame[0]),
        2 => (frame[0], frame[1]),
        3 => (
            (frame[0] + 0.707 * frame[2]).clamp(-1.0, 1.0),
            (frame[1] + 0.707 * frame[2]).clamp(-1.0, 1.0),
        ),
        4 => (
            (frame[0] + 0.707 * frame[2]).clamp(-1.0, 1.0),
            (frame[1] + 0.707 * frame[3]).clamp(-1.0, 1.0),
        ),
        _ => {
            // Standard front L/R + center + optional surround channels (skip LFE index 3 when >= 6).
            let c = frame[2] * 0.707;
            let mut l_acc = frame[0] + c;
            let mut r_acc = frame[1] + c;
            let surround_start = if src_channels >= 6 { 4 } else { 3 };
            let mut ch = surround_start;
            while ch < src_channels {
                l_acc += frame[ch] * 0.5;
                if ch + 1 < src_channels {
                    r_acc += frame[ch + 1] * 0.5;
                } else {
                    r_acc += frame[ch] * 0.5;
                }
                ch += 2;
            }
            (l_acc.clamp(-1.0, 1.0), r_acc.clamp(-1.0, 1.0))
        }
    }
}

/// Converts packed 24-bit little-endian signed PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn pcm_i24_le_to_f32(input: &[u8], out: &mut Vec<f32>) {
    out.clear();
    let count = input.len() / 3;
    out.reserve(count);
    const SCALE: f32 = 1.0 / 8_388_608.0;
    for chunk in input.chunks_exact(3) {
        let raw = ((chunk[0] as i32) << 8) | ((chunk[1] as i32) << 16) | ((chunk[2] as i32) << 24);
        out.push((raw >> 8) as f32 * SCALE);
    }
}

/// Converts interleaved `i32` PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn pcm_i32_to_f32(input: &[i32], valid_bits: u16, out: &mut Vec<f32>) {
    out.clear();
    out.reserve(input.len());
    const SCALE: f32 = 1.0 / 2_147_483_648.0;
    let mask = if (1..32).contains(&valid_bits) {
        !((1u32 << (32 - valid_bits)) - 1)
    } else {
        u32::MAX
    };
    for &s in input {
        let masked = (s as u32 & mask) as i32;
        out.push(masked as f32 * SCALE);
    }
}

/// Downmixes mono, stereo, quad, or multi-channel (`>= 5`) interleaved `f32` PCM to stereo and
/// resamples linearly to `48 kHz` when `src_rate != 48_000`.
pub fn downmix_and_resample_to_48k_stereo_f32(
    input: &[f32],
    src_rate: u32,
    src_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || src_channels == 0 || src_rate == 0 {
        return;
    }
    let src_frames = input.len() / src_channels;
    if src_frames == 0 {
        return;
    }

    if src_channels == 2 && src_rate == AUDIO_SAMPLE_RATE {
        out.extend_from_slice(&input[..src_frames * 2]);
        return;
    }

    // Downmix to interleaved stereo at `src_rate`.
    let mut stereo_buf = Vec::with_capacity(src_frames * 2);
    for frame in input.chunks_exact(src_channels) {
        let (l, r) = downmix_frame_to_stereo(frame, src_channels);
        stereo_buf.push(l);
        stereo_buf.push(r);
    }

    if src_rate == AUDIO_SAMPLE_RATE {
        out.extend_from_slice(&stereo_buf);
        return;
    }

    if src_rate >= 64_000 {
        let passes = (src_rate / AUDIO_SAMPLE_RATE).clamp(1, 3) as usize;
        let mut prev_state = [[0.0f32; 2]; 3];
        apply_anti_alias_prefilter(&mut stereo_buf, passes, &mut prev_state, false);
    }

    let dst_frames = ((src_frames as u64).saturating_mul(AUDIO_SAMPLE_RATE as u64) / src_rate as u64)
        .max(1) as usize;
    out.reserve(dst_frames * 2);
    let step = src_rate as f64 / AUDIO_SAMPLE_RATE as f64;
    let max_idx = src_frames.saturating_sub(1);
    for i in 0..dst_frames {
        let pos = i as f64 * step;
        let idx0 = (pos.floor() as usize).min(max_idx);
        let idx1 = (idx0 + 1).min(max_idx);
        let frac = (pos - idx0 as f64) as f32;
        let inv = 1.0 - frac;
        let l = stereo_buf[idx0 * 2] * inv + stereo_buf[idx1 * 2] * frac;
        let r = stereo_buf[idx0 * 2 + 1] * inv + stereo_buf[idx1 * 2 + 1] * frac;
        out.push(l);
        out.push(r);
    }
}

/// Applies `passes` cascaded causal 2-tap `[0.5, 0.5]` anti-alias prefilter stages in-place
/// on interleaved stereo frames before downsampling from `>= 64 kHz` (e.g. `96 kHz` / `192 kHz`).
/// DC gain is exact `1.0` and Nyquist (`+1, -1`) is nulled on the first pass.
fn apply_anti_alias_prefilter(
    stereo: &mut [f32],
    passes: usize,
    prev_state: &mut [[f32; 2]; 3],
    carry_state: bool,
) {
    let frames = stereo.len() / 2;
    if frames == 0 {
        return;
    }
    let active = passes.clamp(1, 3);
    for (stage, prev) in prev_state.iter_mut().take(active).enumerate() {
        let mut p = if carry_state {
            *prev
        } else {
            [stereo[0], stereo[1]]
        };
        for f in stereo.chunks_exact_mut(2) {
            let cur = [f[0], f[1]];
            f[0] = (cur[0] + p[0]) * 0.5;
            f[1] = (cur[1] + p[1]) * 0.5;
            p = cur;
        }
        let _ = stage;
        *prev = p;
    }
}

/// Stateful continuous-phase stereo linear resampler to `48 kHz` (eliminates packet-boundary
/// clicks and fractional sample clock drift on 44.1 kHz / 96 kHz endpoints).
pub struct StereoResampler {
    phase: f64,
    prev_tail: Option<[f32; 2]>,
    prefilter_prev: [[f32; 2]; 3],
    prefilter_primed: bool,
    stereo_scratch: Vec<f32>,
}

impl Default for StereoResampler {
    fn default() -> Self {
        Self::new()
    }
}

impl StereoResampler {
    pub fn new() -> Self {
        Self {
            phase: 0.0,
            prev_tail: None,
            prefilter_prev: [[0.0; 2]; 3],
            prefilter_primed: false,
            stereo_scratch: Vec::with_capacity(4096),
        }
    }

    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_tail = None;
        self.prefilter_prev = [[0.0; 2]; 3];
        self.prefilter_primed = false;
    }

    pub fn push_interleaved_f32(
        &mut self,
        input: &[f32],
        src_rate: u32,
        src_channels: usize,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        if input.is_empty() || src_channels == 0 || src_rate == 0 {
            return;
        }
        let src_frames = input.len() / src_channels;
        if src_frames == 0 {
            return;
        }
        if src_channels == 2 && src_rate == AUDIO_SAMPLE_RATE {
            out.extend_from_slice(&input[..src_frames * 2]);
            return;
        }

        self.stereo_scratch.clear();
        self.stereo_scratch.reserve(src_frames * 2);
        for frame in input.chunks_exact(src_channels) {
            let (l, r) = downmix_frame_to_stereo(frame, src_channels);
            self.stereo_scratch.push(l);
            self.stereo_scratch.push(r);
        }

        if src_rate == AUDIO_SAMPLE_RATE {
            out.extend_from_slice(&self.stereo_scratch);
            return;
        }

        if src_rate >= 64_000 {
            let passes = (src_rate / AUDIO_SAMPLE_RATE).clamp(1, 3) as usize;
            apply_anti_alias_prefilter(
                &mut self.stereo_scratch,
                passes,
                &mut self.prefilter_prev,
                self.prefilter_primed,
            );
            self.prefilter_primed = true;
        }

        let step = src_rate as f64 / AUDIO_SAMPLE_RATE as f64;
        let last_idx = src_frames - 1;
        let limit = last_idx as f64;
        if self.prev_tail.is_none() {
            self.phase = 0.0;
        }
        while self.phase < limit {
            let (l, r) = if self.phase < 0.0 {
                let tail = self.prev_tail.unwrap_or([
                    self.stereo_scratch[0],
                    self.stereo_scratch[1],
                ]);
                let frac = (self.phase + 1.0).clamp(0.0, 1.0) as f32;
                let inv = 1.0 - frac;
                (
                    tail[0] * inv + self.stereo_scratch[0] * frac,
                    tail[1] * inv + self.stereo_scratch[1] * frac,
                )
            } else {
                let idx0 = self.phase.floor() as usize;
                let idx1 = (idx0 + 1).min(last_idx);
                let frac = (self.phase - idx0 as f64) as f32;
                let inv = 1.0 - frac;
                (
                    self.stereo_scratch[idx0 * 2] * inv + self.stereo_scratch[idx1 * 2] * frac,
                    self.stereo_scratch[idx0 * 2 + 1] * inv
                        + self.stereo_scratch[idx1 * 2 + 1] * frac,
                )
            };
            out.push(l);
            out.push(r);
            self.phase += step;
        }
        self.phase -= src_frames as f64;
        self.prev_tail = Some([
            self.stereo_scratch[last_idx * 2],
            self.stereo_scratch[last_idx * 2 + 1],
        ]);
    }
}

/// Stateful 20 ms (`960` samples/ch) `48 kHz` stereo Opus encoder with automatic silence gating.
pub struct OpusStreamEncoder {
    encoder: OpusEncoder,
    fifo: Vec<f32>,
    packet_buf: Vec<u8>,
    silent_frames: u32,
}

impl OpusStreamEncoder {
    pub fn new() -> Result<Self, HostError> {
        let mut encoder = OpusEncoder::new(AUDIO_SAMPLE_RATE as i32, AUDIO_CHANNELS as usize, Application::Audio)
            .map_err(|e| HostError::Capture(format!("OpusEncoder init failed: {e}")))?;
        encoder.bitrate_bps = AUDIO_BITRATE_BPS;
        Ok(Self {
            encoder,
            fifo: Vec::with_capacity(AUDIO_FRAME_SAMPLES_PER_CH * 4),
            packet_buf: vec![0u8; MAX_PACKET_BYTES],
            silent_frames: 0,
        })
    }

    pub fn reset_buffer(&mut self) {
        self.fifo.clear();
        self.silent_frames = 0;
    }

    pub fn has_pending_fifo(&self) -> bool {
        !self.fifo.is_empty()
    }

    /// Zero-pads and encodes any partial (`< 20 ms`) audio tail trapped in `fifo` when Windows
    /// loopback halts packet delivery on silence, preventing clipped endings.
    pub fn flush_tail_with_silence(
        &mut self,
        out_packets: &mut Vec<Vec<u8>>,
    ) -> Result<(), HostError> {
        const FRAME_FLOATS: usize = AUDIO_FRAME_SAMPLES_PER_CH * (AUDIO_CHANNELS as usize);
        if self.fifo.is_empty() {
            return Ok(());
        }
        if self.silent_frames >= SILENCE_HOLD_FRAMES {
            self.fifo.clear();
            return Ok(());
        }
        let rem = self.fifo.len() % FRAME_FLOATS;
        if rem > 0 {
            self.fifo.resize(self.fifo.len() + (FRAME_FLOATS - rem), 0.0);
        }
        self.push_48k_stereo_f32(&[], out_packets)
    }

    /// Feeds interleaved `48 kHz` stereo `f32` samples and appends encoded 20 ms Opus packets to
    /// `out_packets`. Emits 0 packets after [`SILENCE_HOLD_FRAMES`] consecutive silent frames.
    pub fn push_48k_stereo_f32(
        &mut self,
        samples: &[f32],
        out_packets: &mut Vec<Vec<u8>>,
    ) -> Result<(), HostError> {
        const FRAME_FLOATS: usize = AUDIO_FRAME_SAMPLES_PER_CH * (AUDIO_CHANNELS as usize);
        self.fifo.extend_from_slice(samples);
        let mut consumed = 0usize;
        while consumed + FRAME_FLOATS <= self.fifo.len() {
            let chunk = &self.fifo[consumed..consumed + FRAME_FLOATS];
            consumed += FRAME_FLOATS;

            let mut peak = 0.0f32;
            for &s in chunk {
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
            if peak < SILENCE_PEAK_THRESHOLD {
                if self.silent_frames >= SILENCE_HOLD_FRAMES {
                    continue;
                }
                self.silent_frames = self.silent_frames.saturating_add(1);
            } else {
                self.silent_frames = 0;
            }

            let written = self
                .encoder
                .encode(chunk, AUDIO_FRAME_SAMPLES_PER_CH, &mut self.packet_buf)
                .map_err(|e| HostError::Capture(format!("Opus encode failed: {e}")))?;
            if written > 0 {
                out_packets.push(self.packet_buf[..written].to_vec());
            }
        }
        if consumed > 0 {
            self.fifo.drain(..consumed);
        }
        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use std::time::{Duration, Instant};
    use windows::core::GUID;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    const WAVE_FORMAT_PCM_TAG: u32 = 0x0001;
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u32 = 0x0003;
    const WAVE_FORMAT_EXTENSIBLE_TAG: u32 = 0xFFFE;
    const KSDATAFORMAT_SUBTYPE_PCM_GUID: GUID =
        GUID::from_u128(0x0000_0001_0000_0010_8000_00aa_0038_9b71);
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID: GUID =
        GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);
    const ENDPOINT_CHECK_INTERVAL: Duration = Duration::from_secs(2);
    const SILENCE_DROUGHT_FLUSH_AFTER: Duration = Duration::from_millis(40);

    struct EventHandleGuard(HANDLE);

    impl Drop for EventHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    use super::*;

    /// RAII COM MTA initialization guard for the dedicated `host-audio` thread.
    pub struct ComMtaGuard {
        should_uninit: bool,
    }

    impl ComMtaGuard {
        pub fn new() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // S_OK (0) and S_FALSE (1) both require a matching CoUninitialize call.
            Self {
                should_uninit: hr.0 == 0 || hr.0 == 1,
            }
        }
    }

    impl Default for ComMtaGuard {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for ComMtaGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    #[derive(Clone, Copy)]
    enum SampleFormat {
        Float32,
        Int16,
        Int24,
        Int32 { valid_bits: u16 },
    }

    unsafe fn read_endpoint_id(device: &IMMDevice) -> Option<String> {
        let pwstr = device.GetId().ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0.cast()));
        s
    }

    pub struct WasapiLoopbackCapturer {
        enumerator: IMMDeviceEnumerator,
        active_endpoint_id: String,
        last_endpoint_check: Instant,
        audio_client: IAudioClient,
        capture_client: IAudioCaptureClient,
        event_handle: Option<EventHandleGuard>,
        last_packet_at: Option<Instant>,
        flushed_drought: bool,
        src_rate: u32,
        src_channels: usize,
        sample_fmt: SampleFormat,
        resampler: StereoResampler,
        pcm_scratch: Vec<f32>,
        resample_scratch: Vec<f32>,
    }

    // Owned exclusively by the dedicated `host-audio` MTA thread.
    unsafe impl Send for WasapiLoopbackCapturer {}

    impl WasapiLoopbackCapturer {
        pub fn new() -> Result<Self, HostError> {
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
                        HostError::Capture(format!("MMDeviceEnumerator init failed: {e}"))
                    })?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| {
                        HostError::Capture(format!("GetDefaultAudioEndpoint failed: {e}"))
                    })?;
                let active_endpoint_id = read_endpoint_id(&device).unwrap_or_default();
                let audio_client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| HostError::Capture(format!("IAudioClient Activate failed: {e}")))?;
                let mix_fmt_ptr = audio_client
                    .GetMixFormat()
                    .map_err(|e| HostError::Capture(format!("GetMixFormat failed: {e}")))?;
                let parsed = parse_mix_format(mix_fmt_ptr);
                // 100 ms shared-mode loopback ring absorbs Windows timer ticks with zero added latency.
                // Prefer AUDCLNT_STREAMFLAGS_EVENTCALLBACK to eliminate 8ms polling jitter, falling
                // back cleanly to plain loopback polling if a driver rejects event mode.
                let mut event_handle = None;
                let ev_opt = CreateEventW(None, false, false, None)
                    .ok()
                    .filter(|h| !h.is_invalid());
                let init_res = if let Some(ev) = ev_opt {
                    match audio_client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        1_000_000,
                        0,
                        mix_fmt_ptr,
                        None,
                    ) {
                        Ok(()) => {
                            if audio_client.SetEventHandle(ev).is_ok() {
                                event_handle = Some(EventHandleGuard(ev));
                                Ok(())
                            } else {
                                let _ = CloseHandle(ev);
                                Err(windows::core::Error::from_hresult(
                                    windows::core::HRESULT(-1),
                                ))
                            }
                        }
                        Err(_) => {
                            let _ = CloseHandle(ev);
                            audio_client.Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                AUDCLNT_STREAMFLAGS_LOOPBACK,
                                1_000_000,
                                0,
                                mix_fmt_ptr,
                                None,
                            )
                        }
                    }
                } else {
                    audio_client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        1_000_000,
                        0,
                        mix_fmt_ptr,
                        None,
                    )
                };
                CoTaskMemFree(Some(mix_fmt_ptr.cast()));
                init_res.map_err(|e| {
                    HostError::Capture(format!("IAudioClient Initialize(LOOPBACK) failed: {e}"))
                })?;
                let (src_rate, src_channels, sample_fmt) = parsed?;
                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .map_err(|e| HostError::Capture(format!("GetService(IAudioCaptureClient): {e}")))?;
                audio_client
                    .Start()
                    .map_err(|e| HostError::Capture(format!("IAudioClient Start failed: {e}")))?;

                tracing::info!(
                    src_rate,
                    src_channels,
                    event_driven = event_handle.is_some(),
                    "WASAPI loopback capturer started"
                );
                Ok(Self {
                    enumerator,
                    active_endpoint_id,
                    last_endpoint_check: Instant::now(),
                    audio_client,
                    capture_client,
                    event_handle,
                    last_packet_at: None,
                    flushed_drought: false,
                    src_rate,
                    src_channels,
                    sample_fmt,
                    resampler: StereoResampler::new(),
                    pcm_scratch: Vec::with_capacity(4096),
                    resample_scratch: Vec::with_capacity(4096),
                })
            }
        }

        /// Waits for the next WASAPI loopback buffer event (or sleeps briefly when using polling
        /// fallback). Returns quickly after `timeout_ms` so silence-drought tail flushes fire.
        pub fn wait_for_packet(&self, timeout_ms: u32) {
            if let Some(ref ev) = self.event_handle {
                unsafe {
                    let _ = WaitForSingleObject(ev.0, timeout_ms);
                }
            } else {
                std::thread::sleep(Duration::from_millis(timeout_ms.min(8) as u64));
            }
        }

        /// Drains all immediately available loopback packets and pushes encoded Opus packets.
        /// Returns `Ok(true)` if the default endpoint changed or was invalidated.
        pub fn drain_and_encode(
            &mut self,
            encoder: &mut OpusStreamEncoder,
            out_packets: &mut Vec<Vec<u8>>,
        ) -> Result<bool, HostError> {
            unsafe {
                if self.last_endpoint_check.elapsed() >= ENDPOINT_CHECK_INTERVAL {
                    self.last_endpoint_check = Instant::now();
                    if let Ok(dev) = self.enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                        if let Some(cur_id) = read_endpoint_id(&dev) {
                            if !self.active_endpoint_id.is_empty()
                                && cur_id != self.active_endpoint_id
                            {
                                return Ok(true);
                            }
                        }
                    }
                }
                loop {
                    let packet_frames = match self.capture_client.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => return Ok(true),
                        Err(e) => {
                            return Err(HostError::Capture(format!("GetNextPacketSize failed: {e}")))
                        }
                    };
                    if packet_frames == 0 {
                        if !self.flushed_drought
                            && encoder.has_pending_fifo()
                            && self
                                .last_packet_at
                                .is_some_and(|t| t.elapsed() >= SILENCE_DROUGHT_FLUSH_AFTER)
                        {
                            self.resampler.reset();
                            encoder.flush_tail_with_silence(out_packets)?;
                            self.flushed_drought = true;
                        }
                        return Ok(false);
                    }
                    self.last_packet_at = Some(Instant::now());
                    self.flushed_drought = false;
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    if let Err(e) = self.capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        None,
                        None,
                    ) {
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                            return Ok(true);
                        }
                        return Err(HostError::Capture(format!("GetBuffer failed: {e}")));
                    }

                    let res = (|| -> Result<(), HostError> {
                        if num_frames == 0 {
                            return Ok(());
                        }
                        let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                        if is_silent || data_ptr.is_null() {
                            self.resampler.reset();
                            let stereo_samples = ((num_frames as u64)
                                .saturating_mul(AUDIO_SAMPLE_RATE as u64)
                                / self.src_rate.max(1) as u64) as usize
                                * (AUDIO_CHANNELS as usize);
                            self.resample_scratch.clear();
                            self.resample_scratch.resize(stereo_samples, 0.0);
                            return encoder
                                .push_48k_stereo_f32(&self.resample_scratch, out_packets);
                        }

                        let sample_count = (num_frames as usize).saturating_mul(self.src_channels);
                        match self.sample_fmt {
                            SampleFormat::Float32 => {
                                let slice =
                                    std::slice::from_raw_parts(data_ptr.cast::<f32>(), sample_count);
                                self.resampler.push_interleaved_f32(
                                    slice,
                                    self.src_rate,
                                    self.src_channels,
                                    &mut self.resample_scratch,
                                );
                            }
                            SampleFormat::Int16 => {
                                let slice =
                                    std::slice::from_raw_parts(data_ptr.cast::<i16>(), sample_count);
                                pcm_i16_to_f32(slice, &mut self.pcm_scratch);
                                self.resampler.push_interleaved_f32(
                                    &self.pcm_scratch,
                                    self.src_rate,
                                    self.src_channels,
                                    &mut self.resample_scratch,
                                );
                            }
                            SampleFormat::Int24 => {
                                let byte_count = sample_count.saturating_mul(3);
                                let slice = std::slice::from_raw_parts(
                                    data_ptr.cast::<u8>(),
                                    byte_count,
                                );
                                pcm_i24_le_to_f32(slice, &mut self.pcm_scratch);
                                self.resampler.push_interleaved_f32(
                                    &self.pcm_scratch,
                                    self.src_rate,
                                    self.src_channels,
                                    &mut self.resample_scratch,
                                );
                            }
                            SampleFormat::Int32 { valid_bits } => {
                                let slice =
                                    std::slice::from_raw_parts(data_ptr.cast::<i32>(), sample_count);
                                pcm_i32_to_f32(slice, valid_bits, &mut self.pcm_scratch);
                                self.resampler.push_interleaved_f32(
                                    &self.pcm_scratch,
                                    self.src_rate,
                                    self.src_channels,
                                    &mut self.resample_scratch,
                                );
                            }
                        }
                        encoder.push_48k_stereo_f32(&self.resample_scratch, out_packets)
                    })();

                    let _ = self.capture_client.ReleaseBuffer(num_frames);
                    res?;
                }
            }
        }
    }

    impl Drop for WasapiLoopbackCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }

    unsafe fn parse_mix_format(
        ptr: *const WAVEFORMATEX,
    ) -> Result<(u32, usize, SampleFormat), HostError> {
        if ptr.is_null() {
            return Err(HostError::Capture("WASAPI GetMixFormat returned null".into()));
        }
        let wf = &*ptr;
        let rate = wf.nSamplesPerSec;
        let channels = wf.nChannels as usize;
        let bits = wf.wBitsPerSample;
        let tag = wf.wFormatTag as u32;
        let fmt = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG && bits == 32 {
            SampleFormat::Float32
        } else if tag == WAVE_FORMAT_PCM_TAG && bits == 16 {
            SampleFormat::Int16
        } else if tag == WAVE_FORMAT_PCM_TAG && bits == 24 {
            SampleFormat::Int24
        } else if tag == WAVE_FORMAT_PCM_TAG && bits == 32 {
            SampleFormat::Int32 { valid_bits: 32 }
        } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG && wf.cbSize >= 22 {
            let ext = &*(ptr.cast::<WAVEFORMATEXTENSIBLE>());
            let sub = ext.SubFormat;
            let valid_bits = ext.Samples.wValidBitsPerSample;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID && bits == 32 {
                SampleFormat::Float32
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM_GUID && bits == 16 {
                SampleFormat::Int16
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM_GUID && bits == 24 {
                SampleFormat::Int24
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM_GUID && bits == 32 {
                SampleFormat::Int32 { valid_bits }
            } else {
                return Err(HostError::Capture(format!(
                    "unsupported WASAPI extensible mix format (bits={bits})"
                )));
            }
        } else {
            return Err(HostError::Capture(format!(
                "unsupported WASAPI mix format tag={tag} bits={bits}"
            )));
        };
        Ok((rate, channels, fmt))
    }
}

#[cfg(windows)]
pub use win_impl::{ComMtaGuard, WasapiLoopbackCapturer};

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::OpusDecoder;

    #[test]
    fn opus_encoder_roundtrips_48k_stereo_sine_and_decodes_cleanly() {
        let mut enc = OpusStreamEncoder::new().unwrap();
        let mut dec = OpusDecoder::new(AUDIO_SAMPLE_RATE as i32, AUDIO_CHANNELS as usize).unwrap();
        let total_frames = AUDIO_FRAME_SAMPLES_PER_CH * 5;
        let mut pcm = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let t = i as f32 / AUDIO_SAMPLE_RATE as f32;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
            pcm.push(s);
            pcm.push(s * 0.8);
        }
        let mut packets = Vec::new();
        enc.push_48k_stereo_f32(&pcm, &mut packets).unwrap();
        assert_eq!(packets.len(), 5);

        let mut decoded = vec![0.0f32; AUDIO_FRAME_SAMPLES_PER_CH * 2];
        let mut max_energy = 0.0f32;
        for pkt in &packets {
            assert!(!pkt.is_empty());
            let n = dec
                .decode(pkt, AUDIO_FRAME_SAMPLES_PER_CH, &mut decoded)
                .unwrap();
            assert_eq!(n, AUDIO_FRAME_SAMPLES_PER_CH);
            for &s in &decoded {
                max_energy = max_energy.max(s.abs());
            }
        }
        assert!(max_energy > 0.05, "decoded sine peak too low: {max_energy}");
    }

    #[test]
    fn opus_encoder_suppresses_sustained_silence_after_hold_window() {
        let mut enc = OpusStreamEncoder::new().unwrap();
        let silence_frame = vec![0.0f32; AUDIO_FRAME_SAMPLES_PER_CH * 2];
        let mut packets = Vec::new();
        for _ in 0..(SILENCE_HOLD_FRAMES + 10) {
            enc.push_48k_stereo_f32(&silence_frame, &mut packets).unwrap();
        }
        assert_eq!(packets.len(), SILENCE_HOLD_FRAMES as usize);

        // Non-silent signal resumes packet emission immediately.
        packets.clear();
        let tone: Vec<f32> = (0..AUDIO_FRAME_SAMPLES_PER_CH * 2)
            .map(|i| ((i as f32) * 0.05).sin() * 0.25)
            .collect();
        enc.push_48k_stereo_f32(&tone, &mut packets).unwrap();
        assert_eq!(packets.len(), 1);
    }

    #[test]
    fn downmix_and_resample_handles_mono_44k_and_51_surround() {
        let mono_44k: Vec<f32> = (0..441).map(|i| (i as f32 / 441.0).sin()).collect();
        let mut out = Vec::new();
        downmix_and_resample_to_48k_stereo_f32(&mono_44k, 44_100, 1, &mut out);
        assert_eq!(out.len(), 480 * 2);
        assert!((out[100] - out[101]).abs() < 1e-6);

        let surround_6ch = vec![0.2f32, 0.3, 0.4, 0.9, 0.1, 0.1]; // L, R, C, LFE(skip), SL, SR
        downmix_and_resample_to_48k_stereo_f32(&surround_6ch, 48_000, 6, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0] > 0.4 && out[1] > 0.5);

        // Quad 4.0 keeps BL/BR separated cleanly into L/R.
        let quad = vec![0.1f32, 0.2, 0.4, 0.0]; // FL, FR, BL, BR
        downmix_and_resample_to_48k_stereo_f32(&quad, 48_000, 4, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - (0.1 + 0.707 * 0.4)).abs() < 1e-5);
        assert!((out[1] - 0.2).abs() < 1e-5);
    }

    #[test]
    fn continuous_stereo_resampler_and_24_32bit_pcm_are_drift_free() {
        let mut resampler = StereoResampler::new();
        let mut out = Vec::new();
        let mut total_out_frames = 0usize;
        // 100 packets of 441 frames @ 44.1 kHz = exactly 1.000s -> ~48,000 stereo frames.
        for pkt in 0..100 {
            let mut input = Vec::with_capacity(441 * 2);
            for i in 0..441 {
                let idx = pkt * 441 + i;
                let s = (2.0 * std::f32::consts::PI * 440.0 * (idx as f32 / 44_100.0)).sin() * 0.5;
                input.push(s);
                input.push(-s);
            }
            resampler.push_interleaved_f32(&input, 44_100, 2, &mut out);
            total_out_frames += out.len() / 2;
        }
        assert!(
            (47_990..=48_005).contains(&total_out_frames),
            "unexpected resampled frame count: {total_out_frames}"
        );

        let i24 = [0x00, 0x00, 0x40, 0x00, 0x00, 0xC0]; // +0.5, -0.5
        pcm_i24_le_to_f32(&i24, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 0.5).abs() < 1e-5);

        let i32_samples = [0x4000_0000i32, -0x4000_0000i32]; // +0.5, -0.5
        pcm_i32_to_f32(&i32_samples, 24, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 0.5).abs() < 1e-5);
    }

    #[test]
    fn downmix_3ch_clamps_and_96khz_prefilter_suppresses_nyquist_aliasing() {
        let mut out = Vec::new();
        let ch3 = [0.9f32, 0.8, 0.9];
        downmix_and_resample_to_48k_stereo_f32(&ch3, 48_000, 3, &mut out);
        assert_eq!(out, vec![1.0, 1.0]);

        // Alternating +1/-1 @ 96 kHz is exact 48 kHz Nyquist; prefilter must attenuate it strongly.
        let mut nyquist = Vec::with_capacity(96 * 2);
        for i in 0..96 {
            let s = if i % 2 == 0 { 1.0f32 } else { -1.0f32 };
            nyquist.push(s);
            nyquist.push(s);
        }
        let mut rs = StereoResampler::new();
        rs.push_interleaved_f32(&nyquist, 96_000, 2, &mut out);
        // Skip the single initial-condition sample (i=0); steady-state samples must null Nyquist.
        let max_amp = out[2..].iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(max_amp < 0.05, "expected steady-state Nyquist null, got max={max_amp}");
    }

    #[test]
    fn opus_encoder_flush_tail_with_silence_emits_trapped_partial_frame() {
        let mut enc = OpusStreamEncoder::new().unwrap();
        let mut packets = Vec::new();
        let partial: Vec<f32> = (0..(480 * 2))
            .map(|i| ((i as f32) * 0.05).sin() * 0.3)
            .collect();
        enc.push_48k_stereo_f32(&partial, &mut packets).unwrap();
        assert!(packets.is_empty());
        assert!(enc.has_pending_fifo());
        enc.flush_tail_with_silence(&mut packets).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(!enc.has_pending_fifo());
    }
}
