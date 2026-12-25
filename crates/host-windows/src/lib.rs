pub mod audio;
pub mod autostart;
pub mod capture;
pub mod config;
pub mod control;
pub mod display;
pub mod encode;
pub mod error;
pub mod flow;
pub mod ipc;
pub mod pipeline;
pub mod preview;
pub mod preview_atlas;
pub mod system_ops;
pub mod viewer;
pub mod winlogon_capture;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle as ThreadJoinHandle;
use std::time::{Duration, Instant};

use core_client::{
    run_host_directory_announcer_with_directive, validate_endpoint_config, FileTrustStoreRepo,
    HostAnnounceStatus, HostHandle, HostPreviewUpload, HostScreenState, HostSessionManager,
    HostTransportAcceptor, PreviewWatchDirective, RelayHostAcceptor, SessionConfig, SessionEvent,
    SessionState, TrustStoreRepository,
};
use core_proto::{
    AudioCodec, AudioConfig, AudioFrame, CursorState, FlowConfig, HostLockState, IdrReason,
    MonitorInfo, RelayEndpointConfig, SessionMode, SystemAction, VideoCodec, VideoConfig,
    VideoFrame,
};
use core_transport::{
    DefaultTransportConnector, DirectPathKind, NetworkRouteCache, TransportKind, TransportMode,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::capture::{
    monitor_device_name, AutoCapturer, CaptureBounds, CapturedFrame, ScreenCapturer,
};
use crate::config::{
    cleanup_ipc_token_if_matching, generate_ipc_token, init_dpi_awareness, load_relay_endpoint,
    write_ipc_token, HostConfig, HostIdentityStore, SharedDeviceAuditStore,
};
use crate::control::ControlDispatcher;
use crate::display::{DisplayManager, Win32DisplayManager};
use crate::encode::{MfH264Encoder, VideoEncoder};
use crate::error::HostError;
use crate::flow::HostFlowBridge;
use crate::ipc::{run_ipc_server, CaptureTarget, HostIpcState};
use crate::pipeline::{
    BlockingPop, BoundedDropOldestChannel, StaticFrameFilter, PIPELINE_CHANNEL_CAP,
};

fn format_audit_transport(
    transport: Option<TransportKind>,
    direct_path: DirectPathKind,
) -> &'static str {
    match direct_path {
        DirectPathKind::LanDirect => "LanDirect",
        DirectPathKind::P2pIpv6 => "P2pIpv6",
        DirectPathKind::P2pIpv4 => "P2pIpv4",
        DirectPathKind::None => match transport {
            Some(
                TransportKind::TcpLanDirect
                | TransportKind::QuicLanDirect
                | TransportKind::WssLanDirect
                | TransportKind::NoiseUdpLanDirect,
            ) => "LanDirect",
            Some(TransportKind::NoiseUdp) => "NoiseUdp0Rtt",
            Some(TransportKind::Quic) => "UdpRelay",
            Some(TransportKind::TcpRelay | TransportKind::Wss) => "TcpRelay",
            Some(TransportKind::Mock) | None => "",
        },
    }
}

/// Capacity for encoded H.264/HEVC packets awaiting socket transmission.
/// Backpressure gates *before* encoding at `PRE_ENCODE_BACKPRESSURE_DEPTH = 1` on WAN (zero
/// bufferbloat) and `PRE_ENCODE_BACKPRESSURE_DEPTH_LAN = 2` on LAN Direct so brief Wi-Fi/QUIC write
/// bursts at 60–120fps do not drop encoded frames; slot #3 gives headroom for epoch transitions
/// carrying `VideoConfig + IDR` without evicting mid-GOP P-frames.
const ENCODED_TX_CHANNEL_CAP: usize = 3;
const PRE_ENCODE_BACKPRESSURE_DEPTH: usize = 1;
const PRE_ENCODE_BACKPRESSURE_DEPTH_LAN: usize = 2;

/// Cumulative deadline pacing decision for the encode thread.
///
/// Replaces arrival-drifting `last_start.elapsed() < min_interval` gating so alternating
/// slow/fast captures on a fixed capture grid (e.g., 10ms / 2ms at 60fps or 120fps) never drop
/// every other frame while genuine bursts under active throttling still pace accurately.
pub(crate) fn should_pace_drop_and_advance(
    next_deadline: Option<Instant>,
    now: Instant,
    interval: Duration,
    throttled: bool,
) -> (bool, Instant) {
    let jitter_allowance = if throttled {
        (interval / 6).min(Duration::from_millis(4))
    } else {
        (interval / 2).min(Duration::from_millis(8))
    };
    match next_deadline {
        Some(dl) => {
            if now + jitter_allowance < dl {
                (true, dl)
            } else {
                let advanced = dl + interval;
                let next_dl = if advanced < now {
                    now + interval
                } else {
                    advanced
                };
                (false, next_dl)
            }
        }
        None => (false, now + interval),
    }
}

fn bump_vcfg_and_idr(
    vcfg_req_gen: &AtomicU64,
    sender_need_vcfg: &AtomicBool,
    idr_flag: &AtomicBool,
) {
    sender_need_vcfg.store(true, Ordering::Release);
    vcfg_req_gen.fetch_add(1, Ordering::AcqRel);
    idr_flag.store(true, Ordering::Release);
}

fn drain_ipc_vcfg(
    ipc_need_vcfg: &AtomicBool,
    vcfg_req_gen: &AtomicU64,
    sender_need_vcfg: &AtomicBool,
) {
    if ipc_need_vcfg.swap(false, Ordering::AcqRel) {
        sender_need_vcfg.store(true, Ordering::Release);
        vcfg_req_gen.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
mod os_timing {
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
    };
    use windows::Win32::System::Threading::{
        CreateWaitableTimerExW, GetCurrentProcess, GetCurrentThread, SetPriorityClass,
        SetThreadPriority, SetWaitableTimer, WaitForSingleObject,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, HIGH_PRIORITY_CLASS, INFINITE,
        NORMAL_PRIORITY_CLASS, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
        TIMER_ALL_ACCESS,
    };

    pub struct SessionBoostGuard;

    impl SessionBoostGuard {
        pub fn acquire() -> Self {
            unsafe {
                let _ = timeBeginPeriod(1);
                let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
                let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED);
            }
            Self
        }
    }

    impl Drop for SessionBoostGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
                let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
                let _ = timeEndPeriod(1);
            }
        }
    }

    pub fn elevate_capture_thread() {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }
    }

    pub fn elevate_encode_thread() {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }

    pub struct HighResSleeper {
        timer: Option<HANDLE>,
    }

    impl HighResSleeper {
        pub fn new() -> Self {
            let timer = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
                .ok()
                .filter(|h| !h.is_invalid())
            };
            Self { timer }
        }

        pub fn sleep_until(&self, deadline: Instant) {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let wait = deadline.saturating_duration_since(now);
            if wait < Duration::from_micros(250) {
                return;
            }
            if let Some(handle) = self.timer {
                // Negative relative due time in 100 ns intervals.
                let ticks_100ns = -((wait.as_nanos() / 100).max(1) as i64);
                unsafe {
                    if SetWaitableTimer(handle, &ticks_100ns, 0, None, None, false).is_ok() {
                        let _ = WaitForSingleObject(handle, INFINITE);
                        return;
                    }
                }
            }
            std::thread::sleep(wait);
        }
    }

    impl Drop for HighResSleeper {
        fn drop(&mut self) {
            if let Some(handle) = self.timer.take() {
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod os_timing {
    use std::time::Instant;

    pub struct SessionBoostGuard;
    impl SessionBoostGuard {
        pub fn acquire() -> Self {
            Self
        }
    }
    pub fn elevate_capture_thread() {}
    pub fn elevate_encode_thread() {}
    pub struct HighResSleeper;
    impl HighResSleeper {
        pub fn new() -> Self {
            Self
        }
        pub fn sleep_until(&self, deadline: Instant) {
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep(deadline - now);
            }
        }
    }
}

/// Adaptive cooldown (ms) for coalescing duplicate `Recovery`/`DecodeError`/`PacketLoss` IDR requests
/// (`max(500ms, clamp(ewma_rtt_ms, 200..=1500)ms)`), preventing SoftBank RTT spikes from causing IDR storms.
pub fn recovery_idr_cooldown_ms(ewma_rtt_ms: u64) -> u64 {
    ewma_rtt_ms.clamp(200, 1_500).max(500)
}

/// Faster adaptive cooldown (ms) dedicated to confirmed `IdrReason::PacketLoss` requests
/// (`max(250ms, clamp(ewma_rtt_ms, 200..=800)ms)`), recovering UDP frame drops quickly without
/// causing IDR storms.
pub fn packet_loss_idr_cooldown_ms(ewma_rtt_ms: u64) -> u64 {
    ewma_rtt_ms.clamp(200, 800).max(250)
}

/// Adaptive cooldown (ms) before re-sending a cached static frame for an unacknowledged keyframe
/// (`>= max(350ms, ewma_rtt_ms + 100ms)`), replacing the old 40ms resend loop.
pub fn static_idr_resend_cooldown_ms(ewma_rtt_ms: u64) -> u64 {
    ewma_rtt_ms.saturating_add(100).max(350)
}

fn is_lan_direct_kind(kind: TransportKind) -> bool {
    matches!(
        kind,
        TransportKind::QuicLanDirect
            | TransportKind::WssLanDirect
            | TransportKind::TcpLanDirect
            | TransportKind::NoiseUdpLanDirect
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GopEvictionAction {
    None,
    DropPAndForceIdr,
    BumpVcfgAndIdr,
}

/// Decides whether `run_encode_thread` should admit a frame or defer it under backpressure/pacing.
/// `pipeline_flush` (async HW MFT already holds a `ForceKeyFrame=1` input waiting for one more
/// input to drain its IDR) bypasses `drop_p_until_idr` and pacing just like `force_idr` so a
/// static desktop can never deadlock with its IDR trapped inside the MFT.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_gate_should_allow(
    force_idr: bool,
    pipeline_flush: bool,
    same_epoch_saturated: bool,
    should_pause: bool,
    drop_p_until_idr: bool,
    queued_len: usize,
    backpressure_depth: usize,
    pace_drop: bool,
) -> bool {
    if force_idr || pipeline_flush {
        !same_epoch_saturated
    } else {
        !should_pause && !drop_p_until_idr && queued_len < backpressure_depth && !pace_drop
    }
}

/// Decides recovery action when `push_gop_safe` returns an evicted packet on the active epoch.
/// Evicting a tail P-frame to admit an incoming IDR is clean and MUST NOT trigger `drop_p_until_idr`
/// or a redundant second IDR unless an irreplaceable `VideoConfig` was evicted.
pub(crate) fn gop_eviction_action(
    same_epoch: bool,
    pushed_is_idr: bool,
    pushed_has_vcfg: bool,
    evicted_has_vcfg: bool,
) -> GopEvictionAction {
    if !same_epoch {
        return GopEvictionAction::None;
    }
    if evicted_has_vcfg && !pushed_has_vcfg {
        GopEvictionAction::BumpVcfgAndIdr
    } else if !pushed_is_idr {
        GopEvictionAction::DropPAndForceIdr
    } else {
        GopEvictionAction::None
    }
}

fn effective_direct_path(transport: TransportKind, direct_path: DirectPathKind) -> DirectPathKind {
    if direct_path != DirectPathKind::None {
        direct_path
    } else if is_lan_direct_kind(transport) {
        DirectPathKind::LanDirect
    } else {
        DirectPathKind::None
    }
}

fn codec_to_u8(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::Hevc => 1,
        _ => 0,
    }
}

fn codec_from_u8(raw: u8) -> VideoCodec {
    match raw {
        1 => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    }
}

#[derive(Debug, Clone)]
struct MediaPacket {
    session_gen: u64,
    media_epoch: u64,
    width: u16,
    height: u16,
    is_dual_atlas: bool,
    video_config: Option<VideoConfig>,
    video_frame: VideoFrame,
}

/// Host-side streaming FPS selection mode for a remote session.
///
/// - `Auto`: Option A default — negotiated `Max` on LAN Direct, `60 fps` cap on WAN Relay/P2P.
/// - `Max`: Explicit negotiated ceiling `min(active_monitor_hz, client_refresh_hz)`.
/// - `Fixed(fps)`: Explicit user preset (`60 / 90 / 120`), clamped to active physical monitor Hz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostFpsSelection {
    Auto,
    Max,
    Fixed(u8),
}

pub(crate) fn compute_negotiated_max_fps(
    host_monitor_hz: Option<u8>,
    client_refresh_hz: u8,
    fallback_host_fps: u8,
) -> u8 {
    let host_cap = host_monitor_hz
        .filter(|&hz| hz > 0)
        .unwrap_or_else(|| fallback_host_fps.max(1))
        .clamp(15, 240);
    let client_cap = if client_refresh_hz > 0 {
        client_refresh_hz
    } else {
        60
    }
    .clamp(15, 240);
    host_cap.min(client_cap)
}

pub(crate) fn resolve_effective_session_fps(
    mode: HostFpsSelection,
    is_lan_direct: bool,
    host_monitor_hz: Option<u8>,
    client_refresh_hz: u8,
    fallback_host_fps: u8,
) -> u8 {
    let negotiated_max =
        compute_negotiated_max_fps(host_monitor_hz, client_refresh_hz, fallback_host_fps);
    match mode {
        HostFpsSelection::Auto => {
            if is_lan_direct {
                negotiated_max
            } else {
                host_monitor_hz
                    .filter(|&hz| hz > 0)
                    .map(|hz| hz.clamp(15, 240).min(60))
                    .unwrap_or_else(|| fallback_host_fps.clamp(15, 60))
            }
        }
        HostFpsSelection::Max => negotiated_max,
        HostFpsSelection::Fixed(req) => {
            let requested = req.clamp(15, 240);
            match host_monitor_hz.filter(|&hz| hz > 0) {
                Some(hz) => requested.min(hz.clamp(15, 240)),
                None => requested,
            }
        }
    }
}

/// Computes the target H.264/HEVC encode dimensions and nominal FPS (`WIN-06`).
///
/// - When `scale_to_target` is set (explicit `DisplayConfig` resolution cap such as `1080p` or
///   `720p`), scales `(frame_w, frame_h)` proportionally into `(target_w, target_h)` via
///   `compute_wan_encode_dims` so non-16:9 monitors (e.g. `2560x1600` 16:10 -> `1728x1080` or
///   `1152x720`) NEVER suffer aspect-ratio distortion or physical monitor scrambling.
/// - Otherwise on WAN without manual display override, caps resolution to `1600x1000` (preserving
///   aspect ratio) and nominal FPS to `60` so cross-border relays stay smooth without starving CBR.
/// - On LAN direct (or `跟随被控端` native mode), encodes at native capture size.
#[allow(clippy::too_many_arguments)]
pub fn resolve_encode_dimensions(
    frame_w: u16,
    frame_h: u16,
    target_w: u16,
    target_h: u16,
    target_fps: u8,
    lan_direct: bool,
    manual_display_override: bool,
    scale_to_target: bool,
) -> (u16, u16, u8) {
    let fw = (frame_w.max(2) & !1).max(2);
    let fh = (frame_h.max(2) & !1).max(2);
    let fps = target_fps.max(1);
    if scale_to_target && target_w >= 2 && target_h >= 2 {
        let tw = (target_w & !1).max(2);
        let th = (target_h & !1).max(2);
        let (w, h) = encode::color::compute_wan_encode_dims(fw, fh, tw, th);
        let nominal_fps = if !lan_direct && !manual_display_override {
            fps.min(60)
        } else {
            fps
        };
        (w, h, nominal_fps)
    } else if !lan_direct && !manual_display_override {
        let (w, h) = encode::color::compute_wan_encode_dims(fw, fh, 1600, 1000);
        (w, h, fps.min(60))
    } else {
        (fw, fh, fps)
    }
}

struct CaptureWakeSignal {
    ready: Mutex<bool>,
    cvar: Condvar,
}

impl CaptureWakeSignal {
    fn new() -> Self {
        Self {
            ready: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn notify(&self) {
        if let Ok(mut g) = self.ready.lock() {
            *g = true;
        }
        self.cvar.notify_all();
    }

    fn wait_while_idle(
        &self,
        connected: &AtomicBool,
        preview_active: &AtomicBool,
        shutdown: &AtomicBool,
    ) {
        let mut g = self.ready.lock().unwrap();
        while !connected.load(Ordering::Acquire)
            && !preview_active.load(Ordering::Acquire)
            && !shutdown.load(Ordering::Acquire)
        {
            *g = false;
            g = self.cvar.wait(g).unwrap();
        }
    }

    fn wait_preview_interval(
        &self,
        timeout: Duration,
        connected: &AtomicBool,
        preview_active: &AtomicBool,
        shutdown: &AtomicBool,
    ) {
        let deadline = Instant::now() + timeout;
        let mut g = self.ready.lock().unwrap();
        while !connected.load(Ordering::Acquire)
            && preview_active.load(Ordering::Acquire)
            && !shutdown.load(Ordering::Acquire)
        {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            *g = false;
            let (next_g, wait_res) = self.cvar.wait_timeout(g, deadline - now).unwrap();
            g = next_g;
            if wait_res.timed_out() {
                break;
            }
        }
    }

    /// Waits up to `timeout` strictly while disconnected and without active preview watchers
    /// (used for the 5 s warm-capturer grace so it sleeps at 0% CPU instead of busy-spinning).
    fn wait_idle_timeout(
        &self,
        timeout: Duration,
        connected: &AtomicBool,
        preview_active: &AtomicBool,
        shutdown: &AtomicBool,
    ) {
        let deadline = Instant::now() + timeout;
        let mut g = self.ready.lock().unwrap();
        while !connected.load(Ordering::Acquire)
            && !preview_active.load(Ordering::Acquire)
            && !shutdown.load(Ordering::Acquire)
        {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            *g = false;
            let (next_g, wait_res) = self.cvar.wait_timeout(g, deadline - now).unwrap();
            g = next_g;
            if wait_res.timed_out() {
                break;
            }
        }
    }

    /// Parks the audio capture thread at 0% CPU while disconnected or in silent preview mode.
    #[cfg(windows)]
    fn wait_while_audio_idle(
        &self,
        connected: &AtomicBool,
        preview_mode: &AtomicBool,
        shutdown: &AtomicBool,
    ) {
        let mut g = self.ready.lock().unwrap();
        while (!connected.load(Ordering::Acquire) || preview_mode.load(Ordering::Acquire))
            && !shutdown.load(Ordering::Acquire)
        {
            *g = false;
            g = self.cvar.wait(g).unwrap();
        }
    }

    /// Interruptible backoff sleep for the audio capture thread while retrying init.
    #[cfg(windows)]
    fn wait_audio_timeout(
        &self,
        timeout: Duration,
        connected: &AtomicBool,
        preview_mode: &AtomicBool,
        shutdown: &AtomicBool,
    ) {
        let deadline = Instant::now() + timeout;
        let mut g = self.ready.lock().unwrap();
        while connected.load(Ordering::Acquire)
            && !preview_mode.load(Ordering::Acquire)
            && !shutdown.load(Ordering::Acquire)
        {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            *g = false;
            let (next_g, wait_res) = self.cvar.wait_timeout(g, deadline - now).unwrap();
            g = next_g;
            if wait_res.timed_out() {
                break;
            }
        }
    }
}

enum PreviewEncodeJob {
    Frame {
        frame: CapturedFrame,
        screen_state: HostScreenState,
        locked: bool,
    },
    MultiFrame {
        frames: Vec<preview::MonitorPreviewInput>,
        screen_state: HostScreenState,
        locked: bool,
    },
    MetadataOnly {
        screen_state: HostScreenState,
        locked: bool,
        width: u16,
        height: u16,
    },
}

/// Returns `true` when a remote `SwitchMonitor` request should be rejected because the Windows
/// session is locked and the target monitor does not host the unlock screen (primary monitor).
pub(crate) fn should_reject_monitor_switch_while_locked(
    host_locked: bool,
    requested_index: u32,
    primary_index: u32,
) -> bool {
    host_locked && requested_index != primary_index
}

/// Resolves the effective host lock state from an OS poll against the short post-`LockWorkStation`
/// transition guard (`lock_guard_until_ms`, monotonic ms from `session_clock_epoch`).
/// Returns `(effective_locked, should_clear_guard)`.
fn resolve_polled_lock_state(
    os_locked: bool,
    now_ms: u64,
    lock_guard_until_ms: u64,
) -> (bool, bool) {
    if os_locked {
        (true, lock_guard_until_ms != 0)
    } else if lock_guard_until_ms != 0 && now_ms < lock_guard_until_ms {
        (true, false)
    } else {
        (false, lock_guard_until_ms != 0)
    }
}

fn primary_monitor_index(list: &core_proto::MonitorList) -> u32 {
    list.monitors
        .iter()
        .find(|m| m.is_primary)
        .map(|m| m.index)
        .unwrap_or(0)
}

fn combine_preview_hashes(items: &[preview::MonitorPreviewInput]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325u64;
    let mix = |acc: &mut u64, v: u64| {
        *acc ^= v;
        *acc = acc.wrapping_mul(0x0000_0100_0000_01b3u64);
    };
    mix(&mut h, items.len() as u64);
    for item in items {
        mix(&mut h, item.monitor_index as u64);
        mix(&mut h, item.frame.frame_hash);
    }
    h
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn update_announce_screen_state(
    tx: &watch::Sender<HostAnnounceStatus>,
    locked: bool,
    screen_state: HostScreenState,
) {
    tx.send_if_modified(|st| {
        if st.locked != locked || st.screen_state != screen_state {
            st.locked = locked;
            st.screen_state = screen_state;
            true
        } else {
            false
        }
    });
}

/// Complete headless Windows host runtime owning capture, Media Foundation H.264 encode,
/// bounded drop-oldest queues, active frame-dropping flow control, session management,
/// control/clipboard/cursor/display/privacy dispatch, and localhost HTTP/IPC.
pub struct HostRuntime {
    room_id: String,
    ipc_addr: SocketAddr,
    ipc_state: Arc<HostIpcState>,
    host_handle: Option<HostHandle>,
    display_mgr: Arc<dyn DisplayManager>,
    _display_power_watcher: preview::DisplayPowerWatcher,
    cap_to_enc: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    enc_to_tx: Arc<BoundedDropOldestChannel<MediaPacket>>,
    audio_to_tx: Arc<BoundedDropOldestChannel<(u64, AudioFrame)>>,
    session_connected: Arc<AtomicBool>,
    session_connected_notify: Arc<Notify>,
    preview_watch_active: Arc<AtomicBool>,
    shutdown_flag: Arc<AtomicBool>,
    capture_wake: Arc<CaptureWakeSignal>,
    audio_wake: Arc<CaptureWakeSignal>,
    shutdown_tx: watch::Sender<bool>,
    os_threads: Vec<ThreadJoinHandle<()>>,
    async_tasks: Vec<JoinHandle<()>>,
}

impl Drop for HostRuntime {
    fn drop(&mut self) {
        cleanup_ipc_token_if_matching(&self.ipc_state.data_dir, self.ipc_state.ipc_token());
    }
}

impl HostRuntime {
    /// Starts the Windows host runtime from `HostConfig`, loading persistent Ed25519 identity
    /// and `TrustStore` from `config.data_dir` and connecting to `--relay-cfg` if specified.
    ///
    /// If a persisted `relay_cfg` fails to load or validate (`WIN-04`), logs a warning and starts
    /// cleanly in offline/unconfigured mode so the local IPC & WebUI stay reachable for recovery.
    pub async fn start(config: HostConfig) -> Result<Self, HostError> {
        init_dpi_awareness();
        if !config.ipc_listen.ip().is_loopback() {
            return Err(HostError::Ipc(format!(
                "IPC listen address {} must be a loopback address (127.0.0.1 or ::1)",
                config.ipc_listen
            )));
        }
        let identity_store = HostIdentityStore::load_or_create(&config.data_dir)?;
        let trust_repo: Arc<dyn TrustStoreRepository> =
            Arc::new(FileTrustStoreRepo::new(config.data_dir.join("trust_store.bin")));

        let (relay_config, relay_config_error) = match &config.relay_cfg {
            Some(arg) => match load_relay_endpoint(arg).and_then(|ep| {
                validate_endpoint_config(&ep, config.allow_empty_token_for_test)?;
                Ok(ep)
            }) {
                Ok(ep) => (Some(ep), None),
                Err(err) => {
                    warn!(
                        %err,
                        "saved relay_cfg failed validation/load; starting host runtime in offline mode so local IPC stays reachable"
                    );
                    (None, Some(err.to_string()))
                }
            },
            None => (None, None),
        };

        let acceptor: Option<Arc<dyn HostTransportAcceptor>> = relay_config.as_ref().map(|ep| {
            let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
                NetworkRouteCache::default(),
            )));
            let effective_mode = if ep.is_noise_udp() {
                if config.transport_mode == TransportMode::NoiseUdp {
                    TransportMode::NoiseUdp
                } else {
                    TransportMode::Auto
                }
            } else {
                config.transport_mode
            };
            let mut acc = RelayHostAcceptor::new(
                identity_store.room_id(),
                ep.clone(),
                connector,
                effective_mode,
            )
            .with_fec_mode(config.fec_mode);
            if config.lan_probe {
                // Default to binding 0.0.0.0:0 so Windows Host ALWAYS opens a LAN direct UDP
                // listener and advertises its real Wi-Fi / Ethernet LAN candidates to same-LAN clients!
                let lan_listen = config
                    .lan_listen
                    .or_else(|| Some(SocketAddr::from(([0, 0, 0, 0], 0))));
                acc = acc.with_lan_config(
                    lan_listen,
                    config.lan_include_loopback,
                    None,
                    None,
                );
            }
            Arc::new(acc) as Arc<dyn HostTransportAcceptor>
        });

        Self::start_with_parts_inner(
            config,
            identity_store,
            trust_repo,
            relay_config,
            relay_config_error,
            acceptor,
        )
        .await
    }

    /// Starts `HostRuntime` with custom `TrustStoreRepository` and `HostTransportAcceptor`
    /// (ideal for deterministic integration testing).
    pub async fn start_with_parts(
        config: HostConfig,
        identity_store: HostIdentityStore,
        trust_repo: Arc<dyn TrustStoreRepository>,
        relay_config: Option<RelayEndpointConfig>,
        acceptor: Option<Arc<dyn HostTransportAcceptor>>,
    ) -> Result<Self, HostError> {
        Self::start_with_parts_inner(
            config,
            identity_store,
            trust_repo,
            relay_config,
            None,
            acceptor,
        )
        .await
    }

    async fn start_with_parts_inner(
        config: HostConfig,
        identity_store: HostIdentityStore,
        trust_repo: Arc<dyn TrustStoreRepository>,
        relay_config: Option<RelayEndpointConfig>,
        relay_config_error: Option<String>,
        acceptor: Option<Arc<dyn HostTransportAcceptor>>,
    ) -> Result<Self, HostError> {
        init_dpi_awareness();

        // SEC-03: Refuse non-loopback IPC bind addresses before opening any socket.
        if !config.ipc_listen.ip().is_loopback() {
            return Err(HostError::Ipc(format!(
                "IPC listen address {} must be a loopback address (127.0.0.1 or ::1)",
                config.ipc_listen
            )));
        }

        // Bind IPC listener first so port conflicts fail cleanly before spawning any workers.
        let ipc_listener = TcpListener::bind(config.ipc_listen).await.map_err(|e| {
            HostError::Ipc(format!("failed to bind IPC {}: {e}", config.ipc_listen))
        })?;
        let ipc_addr = ipc_listener.local_addr()?;

        // SEC-03: Generate fresh 256-bit per-boot IPC session token and persist atomically.
        let ipc_token = generate_ipc_token();
        write_ipc_token(&config.data_dir, &ipc_token)?;

        let room_id = identity_store.room_id().to_owned();
        let display_mgr: Arc<dyn DisplayManager> = Arc::new(Win32DisplayManager::new(
            config.width,
            config.height,
            config.fps,
            config.mock_capture,
        ));
        if !config.mock_capture {
            display_mgr.set_active_monitor_device(monitor_device_name(0));
        }
        let init_disp = display_mgr.current();

        let dry_run_input = config.effective_dry_run_input();
        let dispatcher = Arc::new(ControlDispatcher::new(dry_run_input));
        let flow = Arc::new(Mutex::new(HostFlowBridge::new(FlowConfig::default())?));

        let init_target = if config.mock_capture && !config.mock_monitors.is_empty() {
            let m0 = &config.mock_monitors[0];
            dispatcher.set_capture_bounds(CaptureBounds::from_rect(
                m0.left,
                m0.top,
                m0.left.saturating_add(m0.width as i32),
                m0.top.saturating_add(m0.height as i32),
            ));
            CaptureTarget {
                width: m0.width,
                height: m0.height,
                fps: init_disp.fps,
                monitor_index: m0.index,
                scale_to_target: false,
            }
        } else {
            CaptureTarget {
                width: init_disp.target_width,
                height: init_disp.target_height,
                fps: init_disp.fps,
                monitor_index: 0,
                scale_to_target: false,
            }
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let capture_wake = Arc::new(CaptureWakeSignal::new());
        let audio_wake = Arc::new(CaptureWakeSignal::new());
        let session_connected_notify = Arc::new(Notify::new());
        let (capture_reconfigure_tx, capture_reconfigure_rx) = watch::channel(init_target);
        let encode_reconfigure_rx = capture_reconfigure_tx.subscribe();

        let cap_to_enc = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);
        let enc_to_tx = BoundedDropOldestChannel::new(ENCODED_TX_CHANNEL_CAP);
        let audio_to_tx = BoundedDropOldestChannel::new(4);

        let session_connected = Arc::new(AtomicBool::new(false));
        let session_generation = Arc::new(AtomicU64::new(0));
        let media_epoch = Arc::new(AtomicU64::new(0));
        // `need_video_config_flag` accepts legacy one-shot `.store(true)` requests from `ipc.rs`
        // and is drained into monotonic `vcfg_req_gen` + `sender_need_vcfg` so the encode and
        // capture threads never spin on a sticky boolean while a WAN write is in flight.
        let need_video_config_flag = Arc::new(AtomicBool::new(false));
        let sender_need_vcfg_flag = Arc::new(AtomicBool::new(true));
        let vcfg_req_gen = Arc::new(AtomicU64::new(1));
        let quality_reconf_gen = Arc::new(AtomicU64::new(0));
        let force_idr_flag = Arc::new(AtomicBool::new(true));
        let idr_in_pipeline_flag = Arc::new(AtomicBool::new(false));
        let force_dxgi_recovery_flag = Arc::new(AtomicBool::new(false));
        let drop_p_until_idr = Arc::new(AtomicBool::new(false));
        let flow_skip_pframe = Arc::new(AtomicBool::new(false));
        let target_bitrate_kbps = Arc::new(AtomicU32::new(flow.lock().unwrap().target_bitrate_kbps()));
        let pacing_interval_us = Arc::new(AtomicU64::new(
            (1_000_000u64 / init_disp.fps.max(1) as u64).max(4_000),
        ));
        let session_clock_epoch = Instant::now();
        let desired_codec = Arc::new(AtomicU8::new(codec_to_u8(VideoCodec::H264)));
        let client_supports_hevc = Arc::new(AtomicBool::new(false));
        let is_lan_direct_atomic = Arc::new(AtomicBool::new(false));
        let user_display_override = Arc::new(AtomicBool::new(false));
        let ewma_rtt_ms = Arc::new(AtomicU64::new(0));
        let preview_mode = Arc::new(AtomicBool::new(false));
        let preview_dual_atlas_req = Arc::new(AtomicBool::new(false));
        let preview_max_bitrate_kbps = Arc::new(AtomicU32::new(900));
        let preview_target_fps = Arc::new(AtomicU8::new(12));
        let dual_atlas_active = Arc::new(AtomicBool::new(false));
        let zero_copy_accepted = Arc::new(AtomicBool::new(true));
        let static_capture = Arc::new(AtomicBool::new(config.static_capture));
        let encoded_frames = Arc::new(AtomicU64::new(0));
        let skipped_frames = Arc::new(AtomicU64::new(0));

        let (host_handle, event_rx, session_task): (
            Option<HostHandle>,
            Option<mpsc::Receiver<SessionEvent>>,
            Option<JoinHandle<()>>,
        ) = if let Some(acc) = acceptor {
            let effective_lan_listen = if config.lan_probe {
                config
                    .lan_listen
                    .or_else(|| Some(SocketAddr::from(([0, 0, 0, 0], 0))))
            } else {
                None
            };
            let effective_mode = relay_config
                .as_ref()
                .map(|ep| {
                    if ep.is_noise_udp() {
                        if config.transport_mode == TransportMode::NoiseUdp {
                            TransportMode::NoiseUdp
                        } else {
                            TransportMode::Auto
                        }
                    } else {
                        config.transport_mode
                    }
                })
                .unwrap_or(config.transport_mode);
            let sess_cfg = SessionConfig {
                transport_mode: effective_mode,
                fec_mode: config.fec_mode,
                enable_lan_probe: config.lan_probe && effective_mode != TransportMode::ForceWss,
                lan_listen_addr: effective_lan_listen,
                lan_include_loopback: config.lan_include_loopback,
                allow_empty_token_for_test: config.allow_empty_token_for_test,
                allow_vps_key_auto_enroll: config.allow_vps_key_connect,
                ..SessionConfig::default()
            };
            let (h, rx, t) = HostSessionManager::start(
                room_id.clone(),
                identity_store.identity().clone(),
                Arc::clone(&trust_repo),
                acc,
                sess_cfg,
            )?;
            (Some(h), Some(rx), Some(t))
        } else {
            (None, None, None)
        };

        let host_id_pub = identity_store.identity().public_bytes();
        let relay_cfg_uri = relay_config
            .as_ref()
            .and_then(|ep| ep.to_uri().ok());
        let (announce_status_tx, announce_status_rx) = watch::channel(HostAnnounceStatus {
            room_id: room_id.clone(),
            host_name: config.host_name.clone(),
            host_id_pub,
            width: init_disp.target_width,
            height: init_disp.target_height,
            fps: init_disp.fps,
            in_session: false,
            active_client_name: None,
            locked: false,
            screen_state: HostScreenState::Unknown,
            platform: core_proto::HostPlatform::Windows,
        });
        let display_power_watcher = preview::DisplayPowerWatcher::new(config.mock_capture);
        let display_power_state = display_power_watcher.state_atomic();
        let preview_watch_active = Arc::new(AtomicBool::new(false));
        let preview_policy = Arc::new(Mutex::new(preview::PreviewEncodePolicy::default()));
        let preview_policy_epoch = Arc::new(AtomicU64::new(0));
        let (preview_directive_tx, mut preview_directive_rx) =
            watch::channel(PreviewWatchDirective::default());
        let (preview_upload_tx, preview_upload_rx) =
            watch::channel::<Option<HostPreviewUpload>>(None);
        let (preview_enc_tx, preview_enc_rx) =
            std::sync::mpsc::sync_channel::<PreviewEncodeJob>(1);
        let device_audit = Arc::new(SharedDeviceAuditStore::load(&config.data_dir));
        let restart_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let show_notify = Arc::new(Notify::new());
        let monitor_list_notify = Arc::new(Notify::new());
        let client_supports_monitors = Arc::new(AtomicBool::new(false));
        let client_supports_lock_state = Arc::new(AtomicBool::new(false));
        let host_locked_flag = Arc::new(AtomicBool::new(false));
        let lock_transition_guard_until_ms = Arc::new(AtomicU64::new(0));
        let last_lock_hint: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cap_clear_ref = Arc::clone(&cap_to_enc);
        let enc_clear_ref = Arc::clone(&enc_to_tx);
        let audio_clear_ref = Arc::clone(&audio_to_tx);
        let clear_media_queues: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            cap_clear_ref.clear();
            enc_clear_ref.clear();
            audio_clear_ref.clear();
        });

        let ipc_state = Arc::new(HostIpcState {
            room_id: room_id.clone(),
            data_dir: config.data_dir.clone(),
            ipc_token,
            allow_empty_token_for_test: config.allow_empty_token_for_test,
            host_name: RwLock::new(config.host_name.clone()),
            allow_vps_key_connect: AtomicBool::new(config.allow_vps_key_connect),
            lan_probe: AtomicBool::new(config.lan_probe),
            lan_listener_bound: config.lan_probe
                && config.transport_mode != TransportMode::ForceWss,
            relay_cfg_uri,
            relay_config_error,
            fec_mode: RwLock::new(config.fec_mode),
            relay_transport_mode: RwLock::new(
                if config.transport_mode == TransportMode::NoiseUdp {
                    "udp".to_owned()
                } else {
                    "auto".to_owned()
                },
            ),
            device_audit: Arc::clone(&device_audit),
            announce_status_tx: announce_status_tx.clone(),
            restart_notify: Arc::clone(&restart_notify),
            exit_notify: Arc::clone(&exit_notify),
            show_notify: Arc::clone(&show_notify),
            monitor_list_notify: Arc::clone(&monitor_list_notify),
            ui_shell_alive: AtomicBool::new(config.ui_shell_alive_init),
            active_sessions: AtomicUsize::new(0),
            tray_pid: Mutex::new(None),
            trust_repo,
            host_handle: host_handle.clone(),
            relay_config: relay_config.clone(),
            display_mgr: Arc::clone(&display_mgr),
            dispatcher: Arc::clone(&dispatcher),
            flow: Arc::clone(&flow),
            capture_reconfigure_tx,
            mock_capture: config.mock_capture,
            mock_monitors: config.mock_monitors.clone(),
            active_monitor_index: AtomicU32::new(init_target.monitor_index),
            clear_media_queues: Arc::clone(&clear_media_queues),
            media_epoch: Arc::clone(&media_epoch),
            need_video_config_flag: Arc::clone(&need_video_config_flag),
            force_idr_flag: Arc::clone(&force_idr_flag),
            static_capture: Arc::clone(&static_capture),
            encoded_frames: Arc::clone(&encoded_frames),
            skipped_frames: Arc::clone(&skipped_frames),
        });

        let mut os_threads = Vec::new();
        let mut async_tasks = Vec::new();
        if let Some(t) = session_task {
            async_tasks.push(t);
        }
        if let Some(ep) = relay_config {
            let shut = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                run_host_directory_announcer_with_directive(
                    ep,
                    announce_status_rx,
                    preview_directive_tx,
                    preview_upload_rx,
                    shut,
                )
                .await;
            }));
        } else {
            drop(preview_directive_tx);
            drop(preview_upload_rx);
        }

        // Forward directory preview directives (active, budget, quality) immediately to capture & encoder threads.
        {
            let watch_flag = Arc::clone(&preview_watch_active);
            let policy_slot = Arc::clone(&preview_policy);
            let policy_epoch = Arc::clone(&preview_policy_epoch);
            let wake_watch = Arc::clone(&capture_wake);
            let mut shut_watch = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        res = shut_watch.changed() => {
                            if res.is_err() || *shut_watch.borrow() {
                                watch_flag.store(false, Ordering::Release);
                                wake_watch.notify();
                                break;
                            }
                        }
                        chg = preview_directive_rx.changed() => {
                            if chg.is_err() {
                                watch_flag.store(false, Ordering::Release);
                                wake_watch.notify();
                                break;
                            }
                            let dir = *preview_directive_rx.borrow_and_update();
                            let next_policy = preview::PreviewEncodePolicy {
                                max_bytes: dir.max_preview_bytes,
                                quality: dir.quality,
                            };
                            let mut policy_changed = false;
                            {
                                let mut g = policy_slot.lock().unwrap();
                                if *g != next_policy {
                                    *g = next_policy;
                                    policy_changed = true;
                                }
                            }
                            if policy_changed {
                                policy_epoch.fetch_add(1, Ordering::AcqRel);
                            }
                            watch_flag.store(dir.active, Ordering::Release);
                            wake_watch.notify();
                        }
                    }
                }
            }));
        }

        // Lightweight idle lock/display-power status poller (zero screen capture cost).
        if !config.mock_capture {
            let connected_idle = Arc::clone(&session_connected);
            let power_idle = Arc::clone(&display_power_state);
            let disp_idle = Arc::clone(&display_mgr);
            let ann_idle = announce_status_tx.clone();
            let mut shut_idle = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        biased;
                        res = shut_idle.changed() => {
                            if res.is_err() || *shut_idle.borrow() { break; }
                        }
                        _ = tick.tick() => {
                            if connected_idle.load(Ordering::Acquire) {
                                continue;
                            }
                            let privacy = disp_idle.current().privacy_screen;
                            let disp_off = power_idle.load(Ordering::Acquire) == 0;
                            let locked = tokio::task::spawn_blocking(system_ops::is_session_locked)
                                .await
                                .unwrap_or(false);
                            let state = if privacy {
                                HostScreenState::PrivacyBlackout
                            } else if disp_off {
                                HostScreenState::ScreenOff
                            } else if locked {
                                HostScreenState::Locked
                            } else {
                                HostScreenState::Active
                            };
                            update_announce_screen_state(&ann_idle, locked, state);
                        }
                    }
                }
            }));
        }

        // Dedicated 1-slot preview encoder thread (blocks cleanly at 0% CPU when idle).
        {
            let upload_tx = preview_upload_tx;
            let ann_prev = announce_status_tx.clone();
            let policy_enc = Arc::clone(&preview_policy);
            let t = std::thread::Builder::new()
                .name("rh-preview-enc".into())
                .spawn(move || {
                    while let Ok(job) = preview_enc_rx.recv() {
                        let active_policy = *policy_enc.lock().unwrap();
                        match job {
                            PreviewEncodeJob::MetadataOnly {
                                screen_state,
                                locked,
                                width,
                                height,
                            } => {
                                update_announce_screen_state(&ann_prev, locked, screen_state);
                                let _ = upload_tx.send(Some(HostPreviewUpload {
                                    screen_state,
                                    locked,
                                    width,
                                    height,
                                    captured_at_ms: unix_now_ms(),
                                    jpeg_bytes: None,
                                }));
                            }
                            PreviewEncodeJob::Frame {
                                frame,
                                screen_state,
                                locked,
                            } => match preview::encode_captured_frame_to_preview_with_policy(
                                &frame,
                                active_policy,
                            ) {
                                Ok(Some((w, h, jpeg))) => {
                                    update_announce_screen_state(&ann_prev, locked, screen_state);
                                    let _ = upload_tx.send(Some(HostPreviewUpload {
                                        screen_state,
                                        locked,
                                        width: w,
                                        height: h,
                                        captured_at_ms: unix_now_ms(),
                                        jpeg_bytes: Some(jpeg),
                                    }));
                                }
                                Ok(None) => {
                                    update_announce_screen_state(
                                        &ann_prev,
                                        locked,
                                        HostScreenState::ScreenOff,
                                    );
                                    let _ = upload_tx.send(Some(HostPreviewUpload {
                                        screen_state: HostScreenState::ScreenOff,
                                        locked,
                                        width: frame.width,
                                        height: frame.height,
                                        captured_at_ms: unix_now_ms(),
                                        jpeg_bytes: None,
                                    }));
                                }
                                Err(err) => {
                                    debug!(%err, "preview thumbnail encode skipped");
                                }
                            },
                            PreviewEncodeJob::MultiFrame {
                                frames,
                                screen_state,
                                locked,
                            } => match preview::encode_captured_frames_to_multi_preview_with_policy(
                                &frames,
                                active_policy,
                            ) {
                                Ok(Some((w, h, bytes))) => {
                                    update_announce_screen_state(&ann_prev, locked, screen_state);
                                    let _ = upload_tx.send(Some(HostPreviewUpload {
                                        screen_state,
                                        locked,
                                        width: w,
                                        height: h,
                                        captured_at_ms: unix_now_ms(),
                                        jpeg_bytes: Some(bytes),
                                    }));
                                }
                                Ok(None) => {
                                    let (fb_w, fb_h) = frames
                                        .first()
                                        .map(|m| (m.orig_width, m.orig_height))
                                        .unwrap_or((1920, 1080));
                                    update_announce_screen_state(
                                        &ann_prev,
                                        locked,
                                        HostScreenState::ScreenOff,
                                    );
                                    let _ = upload_tx.send(Some(HostPreviewUpload {
                                        screen_state: HostScreenState::ScreenOff,
                                        locked,
                                        width: fb_w,
                                        height: fb_h,
                                        captured_at_ms: unix_now_ms(),
                                        jpeg_bytes: None,
                                    }));
                                }
                                Err(err) => {
                                    debug!(%err, "multi-monitor preview encode skipped");
                                }
                            },
                        }
                    }
                })
                .map_err(|e| HostError::Capture(format!("failed to spawn preview encoder: {e}")))?;
            os_threads.push(t);
        }

        // 1. OS Capture Thread -> cap_to_enc (BoundedDropOldestChannel(2))
        {
            let cap_mode = config.effective_capture_mode();
            let allow_zero_copy_gpu = config.effective_encoder_preference()
                != crate::config::EncoderPreference::Software
                && !config.mock_capture;
            let mock_monitors = config.mock_monitors.clone();
            let mock_timeout_after_first = config.mock_timeout_after_first;
            let cap_tx = Arc::clone(&cap_to_enc);
            let cap_bounds = dispatcher.capture_bounds_handle();
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let cap_media_epoch = Arc::clone(&media_epoch);
            let ipc_need_vcfg = Arc::clone(&need_video_config_flag);
            let sender_need_vcfg = Arc::clone(&sender_need_vcfg_flag);
            let cap_vcfg_gen = Arc::clone(&vcfg_req_gen);
            let idr_flag = Arc::clone(&force_idr_flag);
            let idr_pipe_cap = Arc::clone(&idr_in_pipeline_flag);
            let dxgi_recovery_cap = Arc::clone(&force_dxgi_recovery_flag);
            let host_locked_cap = Arc::clone(&host_locked_flag);
            let static_cap = Arc::clone(&static_capture);
            let rtt_cap = Arc::clone(&ewma_rtt_ms);
            let cap_pacing_us = Arc::clone(&pacing_interval_us);
            let preview_mode_cap = Arc::clone(&preview_mode);
            let preview_dual_atlas_cap = Arc::clone(&preview_dual_atlas_req);
            let preview_target_fps_cap = Arc::clone(&preview_target_fps);
            let dual_atlas_active_cap = Arc::clone(&dual_atlas_active);
            let zero_copy_accepted_cap = Arc::clone(&zero_copy_accepted);
            let mut reconf_rx = capture_reconfigure_rx;
            let shut_rx = shutdown_rx.clone();
            let shut_flag = Arc::clone(&shutdown_flag);
            let wake_sig = Arc::clone(&capture_wake);
            let preview_watch_cap = Arc::clone(&preview_watch_active);
            let preview_policy_epoch_cap = Arc::clone(&preview_policy_epoch);
            let power_state_cap = Arc::clone(&display_power_state);
            let disp_mgr_cap = Arc::clone(&display_mgr);
            let ann_cap = announce_status_tx.clone();
            let t = std::thread::Builder::new()
                .name("host-capture".into())
                .spawn(move || {
                    run_capture_thread(
                        init_target,
                        cap_mode,
                        allow_zero_copy_gpu,
                        mock_monitors,
                        mock_timeout_after_first,
                        cap_tx,
                        cap_bounds,
                        connected,
                        sess_gen,
                        cap_media_epoch,
                        ipc_need_vcfg,
                        sender_need_vcfg,
                        cap_vcfg_gen,
                        idr_flag,
                        idr_pipe_cap,
                        dxgi_recovery_cap,
                        host_locked_cap,
                        static_cap,
                        rtt_cap,
                        cap_pacing_us,
                        preview_mode_cap,
                        preview_dual_atlas_cap,
                        preview_target_fps_cap,
                        dual_atlas_active_cap,
                        zero_copy_accepted_cap,
                        preview_watch_cap,
                        preview_policy_epoch_cap,
                        power_state_cap,
                        disp_mgr_cap,
                        ann_cap,
                        preview_enc_tx,
                        &mut reconf_rx,
                        shut_rx,
                        shut_flag,
                        wake_sig,
                    );
                })
                .map_err(|e| HostError::Capture(format!("failed to spawn capture thread: {e}")))?;
            os_threads.push(t);
        }

        // 2. OS Media Foundation Encode Thread -> enc_to_tx (BoundedDropOldestChannel(2))
        {
            let enc_pref = config.effective_encoder_preference();
            let enc_w = init_disp.target_width;
            let enc_h = init_disp.target_height;
            let enc_fps = init_disp.fps;
            let init_bps = target_bitrate_kbps.load(Ordering::Acquire);
            let cap_rx = Arc::clone(&cap_to_enc);
            let enc_tx = Arc::clone(&enc_to_tx);
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let enc_media_epoch = Arc::clone(&media_epoch);
            let ipc_need_vcfg = Arc::clone(&need_video_config_flag);
            let sender_need_vcfg = Arc::clone(&sender_need_vcfg_flag);
            let enc_vcfg_gen = Arc::clone(&vcfg_req_gen);
            let enc_quality_gen = Arc::clone(&quality_reconf_gen);
            let idr_flag = Arc::clone(&force_idr_flag);
            let idr_pipe_enc = Arc::clone(&idr_in_pipeline_flag);
            let drop_p_gate = Arc::clone(&drop_p_until_idr);
            let flow_enc = Arc::clone(&flow);
            let lan_direct_enc = Arc::clone(&is_lan_direct_atomic);
            let manual_disp_enc = Arc::clone(&user_display_override);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let enc_pacing_us = Arc::clone(&pacing_interval_us);
            let preview_mode_enc = Arc::clone(&preview_mode);
            let preview_target_fps_enc = Arc::clone(&preview_target_fps);
            let dual_atlas_active_enc = Arc::clone(&dual_atlas_active);
            let zero_copy_accepted_enc = Arc::clone(&zero_copy_accepted);
            let codec_atomic = Arc::clone(&desired_codec);
            let enc_count_atomic = Arc::clone(&encoded_frames);
            let skip_count_atomic = Arc::clone(&skipped_frames);
            let t = std::thread::Builder::new()
                .name("host-encode".into())
                .spawn(move || {
                    run_encode_thread(
                        enc_w,
                        enc_h,
                        enc_fps,
                        init_bps,
                        enc_pref,
                        cap_rx,
                        enc_tx,
                        connected,
                        sess_gen,
                        enc_media_epoch,
                        encode_reconfigure_rx,
                        ipc_need_vcfg,
                        sender_need_vcfg,
                        enc_vcfg_gen,
                        enc_quality_gen,
                        idr_flag,
                        idr_pipe_enc,
                        drop_p_gate,
                        flow_enc,
                        lan_direct_enc,
                        manual_disp_enc,
                        bitrate_atomic,
                        enc_pacing_us,
                        preview_mode_enc,
                        preview_target_fps_enc,
                        dual_atlas_active_enc,
                        zero_copy_accepted_enc,
                        codec_atomic,
                        enc_count_atomic,
                        skip_count_atomic,
                    );
                })
                .map_err(|e| HostError::Encode(format!("failed to spawn encode thread: {e}")))?;
            os_threads.push(t);
        }

        // 3. Async Media Sender Task (enc_to_tx -> SessionHandle -> FlowController)
        if let Some(ref handle) = host_handle {
            let enc_rx = Arc::clone(&enc_to_tx);
            let session = handle.session().clone();
            let connected = Arc::clone(&session_connected);
            let connected_notify_tx = Arc::clone(&session_connected_notify);
            let sess_gen = Arc::clone(&session_generation);
            let media_epoch_ref = Arc::clone(&media_epoch);
            let ipc_need_vcfg = Arc::clone(&need_video_config_flag);
            let need_vcfg = Arc::clone(&sender_need_vcfg_flag);
            let tx_vcfg_gen = Arc::clone(&vcfg_req_gen);
            let flow_ref = Arc::clone(&flow);
            let idr_flag = Arc::clone(&force_idr_flag);
            let drop_p_gate = Arc::clone(&drop_p_until_idr);
            let skip_p = Arc::clone(&flow_skip_pframe);
            let lan_direct_tx = Arc::clone(&is_lan_direct_atomic);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let tx_pacing_us = Arc::clone(&pacing_interval_us);
            let start_instant = session_clock_epoch;
            let mut shut_rx = shutdown_rx.clone();

            async_tasks.push(tokio::spawn(async move {
                let mut flow_tick = tokio::time::interval(Duration::from_millis(250));
                flow_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_known_vcfg: Option<VideoConfig> = None;
                let mut last_sent_vcfg: Option<VideoConfig> = None;
                let mut last_session_gen: Option<u64> = None;
                let mut sent_vcfg_epoch: Option<u64> = None;
                let mut sent_idr_epoch: Option<u64> = None;

                loop {
                    let pkt = if !connected.load(Ordering::Acquire) {
                        let conn_notified = connected_notify_tx.notified();
                        tokio::pin!(conn_notified);
                        conn_notified.as_mut().enable();
                        if connected.load(Ordering::Acquire) {
                            continue;
                        }
                        tokio::select! {
                            biased;
                            res = shut_rx.changed() => {
                                if res.is_err() || *shut_rx.borrow() { break; }
                                continue;
                            }
                            _ = conn_notified => {
                                continue;
                            }
                            item = enc_rx.pop() => {
                                match item {
                                    Some(p) => p,
                                    None => break,
                                }
                            }
                        }
                    } else {
                        tokio::select! {
                            biased;
                            res = shut_rx.changed() => {
                                if res.is_err() || *shut_rx.borrow() { break; }
                                continue;
                            }
                            item = enc_rx.pop() => {
                                match item {
                                    Some(p) => p,
                                    None => break,
                                }
                            }
                            _ = flow_tick.tick() => {
                                if connected.load(Ordering::Acquire) {
                                    let now_ms = start_instant.elapsed().as_millis() as u64;
                                    let is_lan = lan_direct_tx.load(Ordering::Acquire);
                                    let mut f = flow_ref.lock().unwrap();
                                    let decision = f.on_periodic_tick(now_ms);
                                    skip_p.store(decision.should_skip_pframe, Ordering::Release);
                                    bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                                    let pacing = f.pre_encode_pacing(240, is_lan);
                                    tx_pacing_us.store(pacing.min_interval_us, Ordering::Release);
                                }
                                continue;
                            }
                        }
                    };
                    drain_ipc_vcfg(&ipc_need_vcfg, &tx_vcfg_gen, &need_vcfg);
                    if !connected.load(Ordering::Acquire)
                        || pkt.session_gen != sess_gen.load(Ordering::Acquire)
                        || pkt.media_epoch != media_epoch_ref.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if last_session_gen != Some(pkt.session_gen) {
                        last_session_gen = Some(pkt.session_gen);
                        last_known_vcfg = None;
                        last_sent_vcfg = None;
                    }
                    // Never reuse a cached VideoConfig across resolution / monitor / atlas transitions.
                    if last_known_vcfg.as_ref().is_some_and(|vc| {
                        vc.width != pkt.width
                            || vc.height != pkt.height
                            || vc.is_dual_atlas != pkt.is_dual_atlas
                    }) {
                        last_known_vcfg = None;
                    }
                    if let Some(ref vc) = pkt.video_config {
                        if !vc.extradata.is_empty()
                            && vc.width == pkt.width
                            && vc.height == pkt.height
                            && vc.is_dual_atlas == pkt.is_dual_atlas
                        {
                            last_known_vcfg = Some(vc.clone());
                        }
                    }

                    // Enforce strict per-epoch VideoConfig -> IDR -> P-frames invariant, AND always
                    // emit a fresh VideoConfig when mid-epoch SPS/PPS changes (e.g. HW -> SW MFT fallback).
                    let mid_epoch_vcfg_changed = pkt.video_config.as_ref().is_some_and(|vc| {
                        !vc.extradata.is_empty() && last_sent_vcfg.as_ref() != Some(vc)
                    });
                    if sent_vcfg_epoch != Some(pkt.media_epoch)
                        || need_vcfg.load(Ordering::Acquire)
                        || mid_epoch_vcfg_changed
                    {
                        if !pkt.video_frame.is_idr {
                            if mid_epoch_vcfg_changed {
                                bump_vcfg_and_idr(&tx_vcfg_gen, &need_vcfg, &idr_flag);
                            } else {
                                idr_flag.store(true, Ordering::Release);
                            }
                            continue;
                        }
                        let vc = pkt
                            .video_config
                            .clone()
                            .filter(|v| {
                                !v.extradata.is_empty()
                                    && v.width == pkt.width
                                    && v.height == pkt.height
                                    && v.is_dual_atlas == pkt.is_dual_atlas
                            })
                            .or_else(|| {
                                last_known_vcfg.clone().filter(|v| {
                                    v.width == pkt.width
                                        && v.height == pkt.height
                                        && v.is_dual_atlas == pkt.is_dual_atlas
                                })
                            });
                        let Some(vcfg) = vc else {
                            bump_vcfg_and_idr(&tx_vcfg_gen, &need_vcfg, &idr_flag);
                            continue;
                        };
                        if !connected.load(Ordering::Acquire)
                            || pkt.session_gen != sess_gen.load(Ordering::Acquire)
                            || pkt.media_epoch != media_epoch_ref.load(Ordering::Acquire)
                        {
                            continue;
                        }
                        match session.send_video_config(vcfg.clone()).await {
                            Ok(_) => {
                                sent_vcfg_epoch = Some(pkt.media_epoch);
                                last_sent_vcfg = Some(vcfg);
                                if media_epoch_ref.load(Ordering::Acquire) == pkt.media_epoch {
                                    need_vcfg.store(false, Ordering::Release);
                                }
                            }
                            Err(err) => {
                                debug!(%err, "send_video_config failed");
                                bump_vcfg_and_idr(&tx_vcfg_gen, &need_vcfg, &idr_flag);
                                continue;
                            }
                        }
                    }

                    if (sent_idr_epoch != Some(pkt.media_epoch)
                        || drop_p_gate.load(Ordering::Acquire))
                        && !pkt.video_frame.is_idr
                    {
                        idr_flag.store(true, Ordering::Release);
                        continue;
                    }

                    if !connected.load(Ordering::Acquire)
                        || pkt.session_gen != sess_gen.load(Ordering::Acquire)
                        || pkt.media_epoch != media_epoch_ref.load(Ordering::Acquire)
                    {
                        continue;
                    }

                    let is_idr = pkt.video_frame.is_idr;
                    // Measure forward-Media RTT before `.await` so host socket send stalls are
                    // reflected in excess-delay QoS rather than hidden inside host buffering.
                    let send_started_ms = start_instant.elapsed().as_millis() as u64;
                    match session.send_video_frame(pkt.video_frame).await {
                        Ok(metrics) => {
                            if is_idr {
                                sent_idr_epoch = Some(pkt.media_epoch);
                                drop_p_gate.store(false, Ordering::Release);
                                if sent_vcfg_epoch == Some(pkt.media_epoch)
                                    && media_epoch_ref.load(Ordering::Acquire) == pkt.media_epoch
                                {
                                    need_vcfg.store(false, Ordering::Release);
                                }
                            }
                            let wire_seq = session.stats().last_sent_video_seq;
                            let mut f = flow_ref.lock().unwrap();
                            f.record_sent_video_frame_at(
                                wire_seq,
                                metrics.send_stall_ms,
                                send_started_ms,
                                true,
                            );
                            if f.take_pending_force_idr() {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                        Err(err) => {
                            debug!(%err, "send_video_frame stopped");
                            // Never allow subsequent P-frames referencing an unsent frame to corrupt decoder state.
                            drop_p_gate.store(true, Ordering::Release);
                            if is_idr && sent_idr_epoch != Some(pkt.media_epoch) {
                                bump_vcfg_and_idr(&tx_vcfg_gen, &need_vcfg, &idr_flag);
                            } else {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                    }
                }
            }));
        }

        // 3b. Windows WASAPI Loopback -> Opus Audio Capture Thread & Async Sender Task
        #[cfg(windows)]
        if !config.mock_capture && host_handle.is_some() {
            let audio_tx = Arc::clone(&audio_to_tx);
            let connected_aud = Arc::clone(&session_connected);
            let preview_aud = Arc::clone(&preview_mode);
            let sess_gen_aud = Arc::clone(&session_generation);
            let shut_flag_aud = Arc::clone(&shutdown_flag);
            let aud_wake = Arc::clone(&audio_wake);
            let t = std::thread::Builder::new()
                .name("host-audio".into())
                .spawn(move || {
                    let _com_guard = audio::ComMtaGuard::new();
                    let mut capturer: Option<audio::WasapiLoopbackCapturer> = None;
                    let mut encoder: Option<audio::OpusStreamEncoder> = None;
                    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(8);
                    let mut last_gen: u64 = 0;
                    let mut last_retry_at: Option<Instant> = None;

                    while !shut_flag_aud.load(Ordering::Acquire) {
                        if !connected_aud.load(Ordering::Acquire)
                            || preview_aud.load(Ordering::Acquire)
                        {
                            capturer = None;
                            encoder = None;
                            last_retry_at = None;
                            aud_wake.wait_while_audio_idle(
                                &connected_aud,
                                &preview_aud,
                                &shut_flag_aud,
                            );
                            continue;
                        }
                        let cur_gen = sess_gen_aud.load(Ordering::Acquire);
                        if cur_gen != last_gen {
                            last_gen = cur_gen;
                            if let Some(ref mut enc) = encoder {
                                enc.reset_buffer();
                            }
                        }
                        if capturer.is_none() || encoder.is_none() {
                            if last_retry_at
                                .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                            {
                                aud_wake.wait_audio_timeout(
                                    Duration::from_millis(250),
                                    &connected_aud,
                                    &preview_aud,
                                    &shut_flag_aud,
                                );
                                continue;
                            }
                            last_retry_at = Some(Instant::now());
                            match (
                                audio::WasapiLoopbackCapturer::new(),
                                audio::OpusStreamEncoder::new(),
                            ) {
                                (Ok(cap), Ok(enc)) => {
                                    capturer = Some(cap);
                                    encoder = Some(enc);
                                }
                                (Err(e), _) | (_, Err(e)) => {
                                    debug!(%e, "audio loopback init unavailable; retrying");
                                    capturer = None;
                                    encoder = None;
                                    aud_wake.wait_audio_timeout(
                                        Duration::from_millis(250),
                                        &connected_aud,
                                        &preview_aud,
                                        &shut_flag_aud,
                                    );
                                    continue;
                                }
                            }
                        }
                        packets.clear();
                        let wait_ms = if let (Some(ref mut cap), Some(ref mut enc)) =
                            (&mut capturer, &mut encoder)
                        {
                            match cap.drain_and_encode(enc, &mut packets) {
                                Ok(true) => {
                                    info!("WASAPI default endpoint changed; reinitializing");
                                    enc.reset_buffer();
                                    capturer = None;
                                    last_retry_at = None;
                                    continue;
                                }
                                Ok(false) => {
                                    for data in packets.drain(..) {
                                        if audio_tx
                                            .push((cur_gen, AudioFrame { data }))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    if enc.has_pending_fifo() { 20 } else { 40 }
                                }
                                Err(e) => {
                                    debug!(%e, "WASAPI drain error; resetting capturer");
                                    enc.reset_buffer();
                                    capturer = None;
                                    last_retry_at = None;
                                    continue;
                                }
                            }
                        } else {
                            8
                        };
                        if let Some(ref cap) = capturer {
                            cap.wait_for_packet(wait_ms);
                        }
                    }
                })
                .map_err(|e| HostError::Capture(format!("failed to spawn audio thread: {e}")))?;
            os_threads.push(t);
        }
        if let Some(ref handle) = host_handle {
            let audio_rx = Arc::clone(&audio_to_tx);
            let session = handle.session().clone();
            let connected = Arc::clone(&session_connected);
            let preview_aud = Arc::clone(&preview_mode);
            let sess_gen = Arc::clone(&session_generation);
            let mut shut_rx = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                let mut sent_cfg_gen: Option<u64> = None;
                loop {
                    let (pkt_gen, frame) = tokio::select! {
                        biased;
                        res = shut_rx.changed() => {
                            if res.is_err() || *shut_rx.borrow() { break; }
                            continue;
                        }
                        item = audio_rx.pop() => {
                            match item {
                                Some(pair) => pair,
                                None => break,
                            }
                        }
                    };
                    if !connected.load(Ordering::Acquire)
                        || preview_aud.load(Ordering::Acquire)
                        || pkt_gen != sess_gen.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if sent_cfg_gen != Some(pkt_gen) {
                        let cfg = AudioConfig {
                            codec: AudioCodec::Opus,
                            sample_rate: audio::AUDIO_SAMPLE_RATE,
                            channels: audio::AUDIO_CHANNELS,
                        };
                        if session.send_audio_config(cfg).await.is_ok() {
                            sent_cfg_gen = Some(pkt_gen);
                        } else {
                            continue;
                        }
                    }
                    let _ = session.send_audio_frame(frame).await;
                }
            }));
        }

        // 4. Async Session Event Dispatcher Task
        if let (Some(handle), Some(mut rx)) = (host_handle.clone(), event_rx) {
            let sess_poll = handle.session().clone();
            let pending_cursor_state: Arc<Mutex<Option<CursorState>>> = Arc::new(Mutex::new(None));
            let cursor_notify = Arc::new(Notify::new());
            let pending_cursor_tx = Arc::clone(&pending_cursor_state);
            let cursor_notify_tx = Arc::clone(&cursor_notify);
            let supports_monitors_ev = Arc::clone(&client_supports_monitors);
            let supports_lock_ev = Arc::clone(&client_supports_lock_state);
            let host_locked_ev = Arc::clone(&host_locked_flag);
            let lock_guard_ev = Arc::clone(&lock_transition_guard_until_ms);
            let last_lock_hint_ev = Arc::clone(&last_lock_hint);
            let clear_queues_ev = Arc::clone(&clear_media_queues);
            let ipc = Arc::clone(&ipc_state);
            let disp_mgr = Arc::clone(&display_mgr);
            let ctrl = Arc::clone(&dispatcher);
            let flow_ref = Arc::clone(&flow);
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let media_epoch_ref = Arc::clone(&media_epoch);
            let need_vcfg = Arc::clone(&sender_need_vcfg_flag);
            let ev_vcfg_gen = Arc::clone(&vcfg_req_gen);
            let ev_quality_gen = Arc::clone(&quality_reconf_gen);
            let idr_flag = Arc::clone(&force_idr_flag);
            let dxgi_recovery_ev = Arc::clone(&force_dxgi_recovery_flag);
            let drop_p_gate = Arc::clone(&drop_p_until_idr);
            let skip_p = Arc::clone(&flow_skip_pframe);
            let lan_direct_ev = Arc::clone(&is_lan_direct_atomic);
            let manual_disp_ev = Arc::clone(&user_display_override);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let ev_pacing_us = Arc::clone(&pacing_interval_us);
            let preview_mode_ev = Arc::clone(&preview_mode);
            let preview_dual_atlas_ev = Arc::clone(&preview_dual_atlas_req);
            let preview_max_br_ev = Arc::clone(&preview_max_bitrate_kbps);
            let preview_fps_ev = Arc::clone(&preview_target_fps);
            let codec_ev = Arc::clone(&desired_codec);
            let supports_hevc_ev = Arc::clone(&client_supports_hevc);
            let allow_hevc_pref = config.effective_encoder_preference() != crate::config::EncoderPreference::Software;
            let fallback_host_fps = config.fps.clamp(15, 240);
            let rtt_atomic = Arc::clone(&ewma_rtt_ms);
            let reconf_tx = ipc.capture_reconfigure_tx.clone();
            let start_instant = session_clock_epoch;
            let mut shut_rx = shutdown_rx.clone();
            let wake_ev = Arc::clone(&capture_wake);
            let aud_wake_ev = Arc::clone(&audio_wake);
            let connected_notify_ev = Arc::clone(&session_connected_notify);

            async_tasks.push(tokio::spawn(async move {
                let mut last_connected_transport: Option<TransportKind> = None;
                let mut last_direct_path: DirectPathKind = DirectPathKind::None;
                let mut last_recovery_idr_at: Option<Instant> = None;
                let mut last_auth_idr_at: Option<Instant> = None;
                let mut last_auth_device_id = String::new();
                let mut last_auth_device_name = String::new();
                let mut audit_session_started = false;
                let mut client_refresh_hz: u8 = 60;
                let mut fps_selection = HostFpsSelection::Auto;
                loop {
                    let ev = tokio::select! {
                        biased;
                        res = shut_rx.changed() => {
                            if res.is_err() || *shut_rx.borrow() { break; }
                            continue;
                        }
                        maybe_ev = rx.recv() => {
                            match maybe_ev {
                                Some(e) => e,
                                None => break,
                            }
                        }
                    };

                    match ev {
                        SessionEvent::DevicePaired(dev) => {
                            info!(device_id = %dev.device_id, device_name = %dev.device_name, "device paired/enrolled");
                            ipc.device_audit.record_paired(&dev.device_id, &dev.device_name);
                        }
                        SessionEvent::SessionReplaced { old_device_id, new_device_id } => {
                            info!(%old_device_id, %new_device_id, "session replaced by incoming client");
                            if audit_session_started {
                                ipc.device_audit.record_session_end("replaced");
                                audit_session_started = false;
                            }
                            preview_mode_ev.store(false, Ordering::Release);
                            preview_dual_atlas_ev.store(false, Ordering::Release);
                            lock_guard_ev.store(0, Ordering::Release);
                            ctrl.reset_session_caches();
                            *pending_cursor_tx.lock().unwrap() = None;
                            supports_monitors_ev.store(false, Ordering::Release);
                            supports_lock_ev.store(false, Ordering::Release);
                            lan_direct_ev.store(false, Ordering::Release);
                            manual_disp_ev.store(false, Ordering::Release);
                            last_connected_transport = None;
                            last_direct_path = DirectPathKind::None;
                            last_recovery_idr_at = None;
                            client_refresh_hz = 60;
                            fps_selection = HostFpsSelection::Auto;
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            connected.store(false, Ordering::Release);
                            clear_queues_ev();
                            ipc.active_sessions.store(0, Ordering::Release);
                            rtt_atomic.store(0, Ordering::Release);
                            bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                            wake_ev.notify();
                            aud_wake_ev.notify();
                            if let Err(err) = disp_mgr.restore() {
                                warn!(%err, "failed to restore display on SessionReplaced");
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            } else {
                                let restored = disp_mgr.current();
                                let mon_list = ipc.current_monitor_list();
                                let (w, h) = mon_list
                                    .monitors
                                    .iter()
                                    .find(|m| m.index == mon_list.active_index)
                                    .filter(|m| m.index != 0)
                                    .map(|m| (m.width, m.height))
                                    .unwrap_or((restored.target_width, restored.target_height));
                                let _ = reconf_tx.send(CaptureTarget {
                                    width: w,
                                    height: h,
                                    fps: restored.fps,
                                    monitor_index: mon_list.active_index,
                                    scale_to_target: false,
                                });
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.width = w;
                                    st.height = h;
                                    st.fps = restored.fps;
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            }
                        }
                        SessionEvent::StateChanged(SessionState::Connected { transport }) => {
                            let cur_stats = handle.stats();
                            let direct_path =
                                effective_direct_path(transport, cur_stats.direct_path);
                            let is_lan = direct_path == DirectPathKind::LanDirect;
                            lan_direct_ev.store(is_lan, Ordering::Release);
                            let target_fps = resolve_effective_session_fps(
                                fps_selection,
                                is_lan,
                                disp_mgr.active_monitor_refresh_hz(),
                                client_refresh_hz,
                                fallback_host_fps,
                            );
                            let is_prev_now = preview_mode_ev.load(Ordering::Acquire);
                            if !is_prev_now {
                                let mut f = flow_ref.lock().unwrap();
                                f.apply_direct_path_profile(direct_path);
                                if fps_selection == HostFpsSelection::Auto {
                                    f.set_auto_ceiling_fps(target_fps, is_lan);
                                } else {
                                    f.set_ceiling_fps(target_fps, true);
                                }
                                bitrate_atomic.store(f.target_bitrate_kbps(), Ordering::Release);
                                let pacing = f.pre_encode_pacing(target_fps, is_lan);
                                ev_pacing_us.store(pacing.min_interval_us, Ordering::Release);
                            }
                            let mut fps_target_changed = false;
                            if connected.load(Ordering::Acquire) && !is_prev_now {
                                ipc.device_audit.update_active_session_transport(
                                    format_audit_transport(Some(transport), direct_path),
                                );
                                let prev_target = *reconf_tx.borrow();
                                if prev_target.fps != target_fps {
                                    let _ = reconf_tx.send(CaptureTarget {
                                        fps: target_fps,
                                        ..prev_target
                                    });
                                    ipc.announce_status_tx.send_modify(|st| {
                                        st.fps = target_fps;
                                    });
                                    fps_target_changed = true;
                                }
                            }
                            let path_or_transport_changed = last_connected_transport
                                .is_some_and(|prev| prev != transport)
                                || (last_connected_transport.is_some()
                                    && last_direct_path != direct_path);
                            if connected.load(Ordering::Acquire)
                                && (path_or_transport_changed || fps_target_changed)
                            {
                                info!(
                                    prev = ?last_connected_transport,
                                    next = ?transport,
                                    prev_path = ?last_direct_path,
                                    next_path = ?direct_path,
                                    target_fps,
                                    "active transport/path transitioned; triggering fresh VideoConfig + IDR"
                                );
                                last_recovery_idr_at = None;
                                media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                drop_p_gate.store(true, Ordering::Release);
                                bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                            }
                            last_connected_transport = Some(transport);
                            last_direct_path = direct_path;
                        }
                        SessionEvent::PeerAuthenticated {
                            device_id,
                            device_name,
                            capabilities,
                            is_preview,
                        } => {
                            let hevc_ok = capabilities.supported_codecs.contains(&VideoCodec::Hevc);
                            supports_hevc_ev.store(hevc_ok, Ordering::Release);
                            client_refresh_hz = if capabilities.refresh_hz > 0 {
                                capabilities.refresh_hz
                            } else {
                                60
                            };
                            fps_selection = HostFpsSelection::Auto;
                            last_auth_device_id = device_id.clone();
                            last_auth_device_name = device_name.clone();
                            preview_mode_ev.store(is_preview, Ordering::Release);
                            let start_dual = is_preview
                                && !host_locked_ev.load(Ordering::Acquire)
                                && ipc.current_monitor_list().monitors.len() >= 2;
                            preview_dual_atlas_ev.store(start_dual, Ordering::Release);
                            // Prefer HEVC/H.265 when both sides support hardware acceleration (40-50% sharper
                            // per bit on WAN/P2P); `mf_h264` falls back cleanly to H.264 if HW HEVC reports reorder > 0.
                            let negotiated_codec = if hevc_ok && allow_hevc_pref {
                                VideoCodec::Hevc
                            } else {
                                VideoCodec::H264
                            };
                            codec_ev.store(codec_to_u8(negotiated_codec), Ordering::Release);
                            info!(
                                %device_id,
                                %device_name,
                                ?negotiated_codec,
                                client_hevc = hevc_ok,
                                client_refresh_hz,
                                is_preview,
                                "client authenticated"
                            );
                            ipc.device_audit.record_connect(&device_id, &device_name);
                            connected.store(false, Ordering::Release);
                            *pending_cursor_tx.lock().unwrap() = None;
                            supports_monitors_ev.store(false, Ordering::Release);
                            supports_lock_ev.store(true, Ordering::Release);
                            lock_guard_ev.store(0, Ordering::Release);
                            manual_disp_ev.store(false, Ordering::Release);
                            let st = handle.stats();
                            last_connected_transport = st.active_transport;
                            last_direct_path = st
                                .active_transport
                                .map_or(st.direct_path, |t| effective_direct_path(t, st.direct_path));
                            last_recovery_idr_at = None;
                            last_auth_idr_at = Some(Instant::now());
                            if !is_preview {
                                ipc.device_audit.record_session_start(
                                    &device_id,
                                    &device_name,
                                    format_audit_transport(last_connected_transport, last_direct_path),
                                );
                                audit_session_started = true;
                            } else {
                                audit_session_started = false;
                            }
                            let initial_lan = last_direct_path == DirectPathKind::LanDirect;
                            lan_direct_ev.store(initial_lan, Ordering::Release);
                            let init_fps = if is_preview {
                                12u8
                            } else {
                                resolve_effective_session_fps(
                                    fps_selection,
                                    initial_lan,
                                    disp_mgr.active_monitor_refresh_hz(),
                                    client_refresh_hz,
                                    fallback_host_fps,
                                )
                            };
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            clear_queues_ev();
                            ctrl.reset_session_caches();
                            {
                                let mut f = flow_ref.lock().unwrap();
                                f.reset_for_new_session();
                                if is_preview {
                                    preview_max_br_ev.store(900, Ordering::Release);
                                    preview_fps_ev.store(12, Ordering::Release);
                                    f.apply_preview_profile(900, 12);
                                } else {
                                    f.apply_direct_path_profile(last_direct_path);
                                    f.set_auto_ceiling_fps(init_fps, initial_lan);
                                }
                                bitrate_atomic.store(f.target_bitrate_kbps(), Ordering::Release);
                                let pacing = f.pre_encode_pacing(init_fps, initial_lan);
                                ev_pacing_us.store(pacing.min_interval_us, Ordering::Release);
                                skip_p.store(false, Ordering::Release);
                            }
                            if !is_preview {
                                let prev_target = *reconf_tx.borrow();
                                if prev_target.fps != init_fps {
                                    let _ = reconf_tx.send(CaptureTarget {
                                        fps: init_fps,
                                        ..prev_target
                                    });
                                }
                            }
                            rtt_atomic.store(0, Ordering::Release);
                            drop_p_gate.store(false, Ordering::Release);
                            bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                            connected.store(true, Ordering::Release);
                            wake_ev.notify();
                            aud_wake_ev.notify();
                            connected_notify_ev.notify_waiters();
                            if is_preview {
                                ipc.active_sessions.store(0, Ordering::Release);
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            } else {
                                ipc.active_sessions.store(1, Ordering::Release);
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.fps = init_fps;
                                    st.in_session = true;
                                    st.active_client_name = Some(device_name.clone());
                                });
                            }
                            // Push initial HostLockState immediately on PeerAuthenticated so the
                            // client knows right away whether the host is locked and starts live
                            // Winlogon streaming without waiting for a periodic poll tick.
                            {
                                *last_lock_hint_ev.lock().unwrap() = None;
                                let sess_init = handle.session().clone();
                                let dry_init = ctrl.is_dry_run();
                                let uipi_init = ctrl.uipi_blocked_seq();
                                let locked_init_flag = Arc::clone(&host_locked_ev);
                                let ipc_init_lock = Arc::clone(&ipc);
                                let supports_mon_init = Arc::clone(&supports_monitors_ev);
                                tokio::spawn(async move {
                                    let (locked, svc_ready) = tokio::task::spawn_blocking(move || {
                                        if dry_init {
                                            (false, false)
                                        } else {
                                            (
                                                system_ops::is_session_locked(),
                                                system_ops::cached_service_status().pipe_ready,
                                            )
                                        }
                                    })
                                    .await
                                    .unwrap_or((false, false));
                                    locked_init_flag.store(locked, Ordering::Release);
                                    if locked {
                                        let list_now = ipc_init_lock.current_monitor_list();
                                        let primary_idx = primary_monitor_index(&list_now);
                                        if list_now.active_index != primary_idx {
                                            let _ = ipc_init_lock.switch_monitor(primary_idx);
                                            if supports_mon_init.load(Ordering::Acquire) {
                                                let updated = ipc_init_lock.current_monitor_list();
                                                let _ = sess_init.send_monitor_list(updated).await;
                                            }
                                        }
                                    }
                                    let _ = sess_init
                                        .send_host_lock_state(HostLockState {
                                            locked,
                                            service_ready: svc_ready,
                                            status_hint: None,
                                            uipi_blocked_seq: uipi_init,
                                        })
                                        .await;
                                });
                            }
                        }
                        SessionEvent::SessionModeChanged(cfg) => {
                            let was_preview = preview_mode_ev.load(Ordering::Acquire);
                            match cfg.mode {
                                SessionMode::Preview => {
                                    let max_br = if cfg.max_bitrate_kbps == 0 {
                                        900
                                    } else {
                                        cfg.max_bitrate_kbps.clamp(400, 2_500)
                                    };
                                    let fps = if cfg.target_fps == 0 {
                                        12
                                    } else {
                                        cfg.target_fps.clamp(5, 24)
                                    };
                                    let prev_dual = preview_dual_atlas_ev
                                        .swap(cfg.composite_dual_monitor, Ordering::AcqRel);
                                    preview_max_br_ev.store(max_br, Ordering::Release);
                                    preview_fps_ev.store(fps, Ordering::Release);
                                    preview_mode_ev.store(true, Ordering::Release);
                                    {
                                        let mut f = flow_ref.lock().unwrap();
                                        f.apply_preview_profile(max_br, fps);
                                        bitrate_atomic
                                            .store(f.target_bitrate_kbps(), Ordering::Release);
                                        let is_lan = lan_direct_ev.load(Ordering::Acquire);
                                        let pacing = f.pre_encode_pacing(fps, is_lan);
                                        ev_pacing_us
                                            .store(pacing.min_interval_us, Ordering::Release);
                                    }
                                    if !was_preview || prev_dual != cfg.composite_dual_monitor {
                                        media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                        drop_p_gate.store(true, Ordering::Release);
                                        clear_queues_ev();
                                        bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                    }
                                    ipc.active_sessions.store(0, Ordering::Release);
                                    ipc.announce_status_tx.send_modify(|st| {
                                        st.in_session = false;
                                        st.active_client_name = None;
                                    });
                                    wake_ev.notify();
                                    aud_wake_ev.notify();
                                    info!(
                                        max_br,
                                        fps,
                                        dual = cfg.composite_dual_monitor,
                                        "session entered read-only live preview mode"
                                    );
                                }
                                SessionMode::Interactive => {
                                    preview_mode_ev.store(false, Ordering::Release);
                                    preview_dual_atlas_ev.store(false, Ordering::Release);
                                    if cfg.target_monitor_index != u32::MAX
                                        && !host_locked_ev.load(Ordering::Acquire)
                                    {
                                        if let Ok(list) =
                                            ipc.switch_monitor(cfg.target_monitor_index)
                                        {
                                            if supports_monitors_ev.load(Ordering::Acquire) {
                                                let _ =
                                                    handle.session().send_monitor_list(list).await;
                                            }
                                        }
                                    }
                                    let is_lan = lan_direct_ev.load(Ordering::Acquire);
                                    let target_fps = resolve_effective_session_fps(
                                        fps_selection,
                                        is_lan,
                                        disp_mgr.active_monitor_refresh_hz(),
                                        client_refresh_hz,
                                        fallback_host_fps,
                                    );
                                    {
                                        let mut f = flow_ref.lock().unwrap();
                                        if was_preview {
                                            f.exit_preview_to_interactive(
                                                last_direct_path,
                                                target_fps,
                                            );
                                        } else {
                                            f.clear_user_override();
                                            f.apply_direct_path_profile(last_direct_path);
                                            f.set_auto_ceiling_fps(target_fps, is_lan);
                                        }
                                        bitrate_atomic
                                            .store(f.target_bitrate_kbps(), Ordering::Release);
                                        let pacing = f.pre_encode_pacing(target_fps, is_lan);
                                        ev_pacing_us
                                            .store(pacing.min_interval_us, Ordering::Release);
                                        skip_p.store(false, Ordering::Release);
                                    }
                                    let prev_target = *reconf_tx.borrow();
                                    let mon_list = ipc.current_monitor_list();
                                    let (w, h) = mon_list
                                        .monitors
                                        .iter()
                                        .find(|m| m.index == mon_list.active_index)
                                        .map(|m| (m.width, m.height))
                                        .unwrap_or((prev_target.width, prev_target.height));
                                    let _ = reconf_tx.send(CaptureTarget {
                                        width: w,
                                        height: h,
                                        fps: target_fps,
                                        monitor_index: mon_list.active_index,
                                        scale_to_target: false,
                                    });
                                    media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                    drop_p_gate.store(true, Ordering::Release);
                                    clear_queues_ev();
                                    bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                    wake_ev.notify();
                                    aud_wake_ev.notify();
                                    connected_notify_ev.notify_waiters();
                                    ipc.active_sessions.store(1, Ordering::Release);
                                    ipc.announce_status_tx.send_modify(|st| {
                                        st.width = w;
                                        st.height = h;
                                        st.fps = target_fps;
                                        st.in_session = true;
                                        if !last_auth_device_name.is_empty() {
                                            st.active_client_name =
                                                Some(last_auth_device_name.clone());
                                        }
                                    });
                                    if was_preview && !audit_session_started {
                                        ipc.device_audit.record_session_start(
                                            &last_auth_device_id,
                                            &last_auth_device_name,
                                            format_audit_transport(
                                                last_connected_transport,
                                                last_direct_path,
                                            ),
                                        );
                                        audit_session_started = true;
                                    }
                                    info!(
                                        monitor_index = mon_list.active_index,
                                        target_fps,
                                        was_preview,
                                        "session upgraded in-place to Interactive mode"
                                    );
                                }
                            }
                        }
                        ev_end @ (SessionEvent::StateChanged(SessionState::Disconnected)
                        | SessionEvent::StateChanged(SessionState::Failed { .. })
                        | SessionEvent::DeviceRevoked { .. }) => {
                            let end_reason = match &ev_end {
                                SessionEvent::StateChanged(SessionState::Disconnected) => {
                                    "disconnected"
                                }
                                SessionEvent::StateChanged(SessionState::Failed { .. }) => "failed",
                                SessionEvent::DeviceRevoked { .. } => "revoked",
                                _ => "disconnected",
                            };
                            if audit_session_started {
                                ipc.device_audit.record_session_end(end_reason);
                                audit_session_started = false;
                            }
                            preview_mode_ev.store(false, Ordering::Release);
                            preview_dual_atlas_ev.store(false, Ordering::Release);
                            lock_guard_ev.store(0, Ordering::Release);
                            ctrl.reset_session_caches();
                            *pending_cursor_tx.lock().unwrap() = None;
                            supports_monitors_ev.store(false, Ordering::Release);
                            supports_lock_ev.store(false, Ordering::Release);
                            lan_direct_ev.store(false, Ordering::Release);
                            manual_disp_ev.store(false, Ordering::Release);
                            last_connected_transport = None;
                            last_direct_path = DirectPathKind::None;
                            last_recovery_idr_at = None;
                            client_refresh_hz = 60;
                            fps_selection = HostFpsSelection::Auto;
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            ipc.active_sessions.store(0, Ordering::Release);
                            connected.store(false, Ordering::Release);
                            rtt_atomic.store(0, Ordering::Release);
                            clear_queues_ev();
                            bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                            wake_ev.notify();
                            aud_wake_ev.notify();
                            if let Err(err) = disp_mgr.restore() {
                                warn!(%err, "failed to restore display on disconnect");
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            } else {
                                let restored = disp_mgr.current();
                                let mon_list = ipc.current_monitor_list();
                                let (w, h) = mon_list
                                    .monitors
                                    .iter()
                                    .find(|m| m.index == mon_list.active_index)
                                    .filter(|m| m.index != 0)
                                    .map(|m| (m.width, m.height))
                                    .unwrap_or((restored.target_width, restored.target_height));
                                let _ = reconf_tx.send(CaptureTarget {
                                    width: w,
                                    height: h,
                                    fps: restored.fps,
                                    monitor_index: mon_list.active_index,
                                    scale_to_target: false,
                                });
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.width = w;
                                    st.height = h;
                                    st.fps = restored.fps;
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            }
                        }
                        SessionEvent::MediaAck(ack) => {
                            let now_ms = start_instant.elapsed().as_millis() as u64;
                            let is_lan = lan_direct_ev.load(Ordering::Acquire);
                            let mut f = flow_ref.lock().unwrap();
                            let decision = f.on_media_ack_at(ack, now_ms);
                            rtt_atomic.store(f.ewma_rtt_ms(), Ordering::Release);
                            skip_p.store(decision.should_skip_pframe, Ordering::Release);
                            bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                            let pacing = f.pre_encode_pacing(240, is_lan);
                            ev_pacing_us.store(pacing.min_interval_us, Ordering::Release);
                            if decision.force_idr || f.take_pending_force_idr() {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                        SessionEvent::IdrRequested { reason } => {
                            match reason {
                                IdrReason::Initial => {
                                    if last_auth_idr_at
                                        .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
                                    {
                                        debug!("deduplicating redundant Initial IDR within 500ms of PeerAuthenticated");
                                    } else {
                                        media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                        flow_ref.lock().unwrap().on_idr_requested(reason);
                                        bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                    }
                                }
                                IdrReason::SurfaceRecreated => {
                                    media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                    flow_ref.lock().unwrap().on_idr_requested(reason);
                                    bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                }
                                IdrReason::Recovery
                                | IdrReason::DecodeError
                                | IdrReason::PacketLoss => {
                                    let ewma_rtt = flow_ref.lock().unwrap().ewma_rtt_ms();
                                    let cooldown = if reason == IdrReason::PacketLoss {
                                        Duration::from_millis(packet_loss_idr_cooldown_ms(ewma_rtt))
                                    } else {
                                        Duration::from_millis(recovery_idr_cooldown_ms(ewma_rtt))
                                    };
                                    if last_recovery_idr_at
                                        .is_some_and(|t| t.elapsed() < cooldown)
                                    {
                                        debug!(
                                            ?reason,
                                            ewma_rtt,
                                            cooldown_ms = cooldown.as_millis() as u64,
                                            "coalescing duplicate recovery IDR request within adaptive cooldown"
                                        );
                                    } else {
                                        last_recovery_idr_at = Some(Instant::now());
                                        flow_ref.lock().unwrap().on_idr_requested(reason);
                                        bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                    }
                                }
                            }
                        }
                        SessionEvent::MonitorsRequested => {
                            supports_monitors_ev.store(true, Ordering::Release);
                            let list = ipc.current_monitor_list();
                            let _ = handle.session().send_monitor_list(list).await;
                        }
                        SessionEvent::SystemAction(action) => {
                            supports_lock_ev.store(true, Ordering::Release);
                            if preview_mode_ev.load(Ordering::Acquire)
                                && !matches!(
                                    action,
                                    SystemAction::QueryLockState
                                        | SystemAction::LockScreen
                                        | SystemAction::Restart
                                        | SystemAction::Shutdown
                                        | SystemAction::UnlockScreen { .. }
                                )
                            {
                                debug!(?action, "ignored SystemAction while in preview mode");
                                continue;
                            }
                            let dry = ctrl.is_dry_run();
                            let sess = handle.session().clone();
                            let uipi_seq = ctrl.uipi_blocked_seq();
                            match action {
                                SystemAction::QueryLockState => {
                                    let st = tokio::task::spawn_blocking(move || {
                                        let locked = if dry { false } else { system_ops::is_session_locked() };
                                        let svc = if dry { false } else { system_ops::cached_service_status().pipe_ready };
                                        HostLockState {
                                            locked,
                                            service_ready: svc,
                                            status_hint: None,
                                            uipi_blocked_seq: uipi_seq,
                                        }
                                    })
                                    .await
                                    .unwrap_or_default();
                                    let _ = sess.send_host_lock_state(st).await;
                                }
                                SystemAction::LockScreen => {
                                    info!("remote client requested LockScreen");
                                    ctrl.reset_session_caches();
                                    if !dry {
                                        let res = tokio::task::spawn_blocking(system_ops::lock_workstation)
                                            .await
                                            .unwrap_or_else(|e| Err(e.to_string()));
                                        let svc = tokio::task::spawn_blocking(|| {
                                            system_ops::cached_service_status().pipe_ready
                                        })
                                        .await
                                        .unwrap_or(false);
                                        let hint = res.err().map(|e| format!("锁屏失败: {e}"));
                                        if hint.is_none() {
                                            lock_guard_ev.store(
                                                (start_instant.elapsed().as_millis() as u64)
                                                    .saturating_add(1_200),
                                                Ordering::Release,
                                            );
                                            host_locked_ev.store(true, Ordering::Release);
                                            preview_dual_atlas_ev.store(false, Ordering::Release);
                                            update_announce_screen_state(
                                                &ipc.announce_status_tx,
                                                true,
                                                HostScreenState::Locked,
                                            );
                                            bump_vcfg_and_idr(
                                                &ev_vcfg_gen,
                                                &need_vcfg,
                                                &idr_flag,
                                            );
                                            wake_ev.notify();
                                        }
                                        let _ = sess
                                            .send_host_lock_state(HostLockState {
                                                locked: hint.is_none(),
                                                service_ready: svc,
                                                status_hint: hint,
                                                uipi_blocked_seq: uipi_seq,
                                            })
                                            .await;
                                    }
                                }
                                SystemAction::Restart => {
                                    info!("remote client requested Restart");
                                    ctrl.reset_session_caches();
                                    if !dry {
                                        let _ = tokio::task::spawn_blocking(system_ops::restart_computer).await;
                                    }
                                }
                                SystemAction::Shutdown => {
                                    info!("remote client requested Shutdown");
                                    ctrl.reset_session_caches();
                                    if !dry {
                                        let _ = tokio::task::spawn_blocking(system_ops::shutdown_computer).await;
                                    }
                                }
                                SystemAction::UnlockScreen { mut credential } => {
                                    info!("remote client requested UnlockScreen");
                                    lock_guard_ev.store(0, Ordering::Release);
                                    if dry {
                                        system_ops::zeroize_string(&mut credential);
                                        let _ = sess
                                            .send_host_lock_state(HostLockState {
                                                locked: false,
                                                service_ready: true,
                                                status_hint: None,
                                                uipi_blocked_seq: uipi_seq,
                                            })
                                            .await;
                                    } else {
                                        let unlock_task_sess = sess.clone();
                                        let need_vcfg_unlock = Arc::clone(&need_vcfg);
                                        let vcfg_gen_unlock = Arc::clone(&ev_vcfg_gen);
                                        let idr_unlock = Arc::clone(&idr_flag);
                                        let dxgi_recovery_unlock = Arc::clone(&dxgi_recovery_ev);
                                        let locked_unlock = Arc::clone(&host_locked_ev);
                                        let lock_guard_unlock = Arc::clone(&lock_guard_ev);
                                        let hint_unlock = Arc::clone(&last_lock_hint_ev);
                                        let ipc_unlock = Arc::clone(&ipc);
                                        let preview_mode_unlock = Arc::clone(&preview_mode_ev);
                                        let preview_dual_atlas_unlock =
                                            Arc::clone(&preview_dual_atlas_ev);
                                        let wake_unlock = Arc::clone(&wake_ev);
                                        tokio::spawn(async move {
                                            let res = tokio::task::spawn_blocking(move || {
                                                let r = system_ops::request_service_unlock(&credential);
                                                system_ops::zeroize_string(&mut credential);
                                                match r {
                                                    Ok(()) => {
                                                        // Service pipe succeeded and session unlocked;
                                                        // avoid redundant SCM/pipe probe before sending state.
                                                        (Ok(()), false, true)
                                                    }
                                                    Err(msg) => {
                                                        let locked = system_ops::is_session_locked();
                                                        let svc = system_ops::refresh_service_status().pipe_ready;
                                                        (Err(msg), locked, svc)
                                                    }
                                                }
                                            })
                                            .await;
                                            let next_state = match res {
                                                Ok((Ok(()), locked, svc)) => {
                                                    if !locked {
                                                        lock_guard_unlock.store(0, Ordering::Release);
                                                    }
                                                    locked_unlock.store(locked, Ordering::Release);
                                                    if !locked {
                                                        *hint_unlock.lock().unwrap() = None;
                                                        update_announce_screen_state(
                                                            &ipc_unlock.announce_status_tx,
                                                            false,
                                                            HostScreenState::Active,
                                                        );
                                                        if preview_mode_unlock.load(Ordering::Acquire)
                                                            && ipc_unlock
                                                                .current_monitor_list()
                                                                .monitors
                                                                .len()
                                                                >= 2
                                                        {
                                                            preview_dual_atlas_unlock
                                                                .store(true, Ordering::Release);
                                                        }
                                                        bump_vcfg_and_idr(
                                                            &vcfg_gen_unlock,
                                                            &need_vcfg_unlock,
                                                            &idr_unlock,
                                                        );
                                                        dxgi_recovery_unlock
                                                            .store(true, Ordering::Release);
                                                        wake_unlock.notify();
                                                    }
                                                    HostLockState {
                                                        locked,
                                                        service_ready: svc,
                                                        status_hint: None,
                                                        uipi_blocked_seq: uipi_seq,
                                                    }
                                                }
                                                Ok((Err(msg), locked, svc)) => {
                                                    if !locked {
                                                        lock_guard_unlock.store(0, Ordering::Release);
                                                    }
                                                    locked_unlock.store(locked, Ordering::Release);
                                                    if !locked {
                                                        *hint_unlock.lock().unwrap() = None;
                                                        update_announce_screen_state(
                                                            &ipc_unlock.announce_status_tx,
                                                            false,
                                                            HostScreenState::Active,
                                                        );
                                                        if preview_mode_unlock.load(Ordering::Acquire)
                                                            && ipc_unlock
                                                                .current_monitor_list()
                                                                .monitors
                                                                .len()
                                                                >= 2
                                                        {
                                                            preview_dual_atlas_unlock
                                                                .store(true, Ordering::Release);
                                                        }
                                                        bump_vcfg_and_idr(
                                                            &vcfg_gen_unlock,
                                                            &need_vcfg_unlock,
                                                            &idr_unlock,
                                                        );
                                                        dxgi_recovery_unlock
                                                            .store(true, Ordering::Release);
                                                        wake_unlock.notify();
                                                    } else {
                                                        *hint_unlock.lock().unwrap() =
                                                            Some(msg.clone());
                                                    }
                                                    HostLockState {
                                                        locked,
                                                        service_ready: svc,
                                                        status_hint: if locked {
                                                            Some(msg)
                                                        } else {
                                                            None
                                                        },
                                                        uipi_blocked_seq: uipi_seq,
                                                    }
                                                }
                                                Err(_) => {
                                                    let msg = "解锁任务异常中断，请重试".to_owned();
                                                    *hint_unlock.lock().unwrap() = Some(msg.clone());
                                                    HostLockState {
                                                        locked: true,
                                                        service_ready: false,
                                                        status_hint: Some(msg),
                                                        uipi_blocked_seq: uipi_seq,
                                                    }
                                                }
                                            };
                                            let _ = unlock_task_sess
                                                .send_host_lock_state(next_state)
                                                .await;
                                        });
                                    }
                                }
                            }
                        }
                        SessionEvent::SwitchMonitor(sm) => {
                            if preview_mode_ev.load(Ordering::Acquire) {
                                continue;
                            }
                            supports_monitors_ev.store(true, Ordering::Release);
                            let list_now = ipc.current_monitor_list();
                            let primary_idx = primary_monitor_index(&list_now);
                            if should_reject_monitor_switch_while_locked(
                                host_locked_ev.load(Ordering::Acquire),
                                sm.monitor_index,
                                primary_idx,
                            ) {
                                info!(
                                    requested = sm.monitor_index,
                                    primary_idx,
                                    "rejected SwitchMonitor while Windows session is locked"
                                );
                                let updated = if list_now.active_index != primary_idx {
                                    ipc.switch_monitor(primary_idx).unwrap_or(list_now)
                                } else {
                                    list_now
                                };
                                let _ = handle.session().send_monitor_list(updated).await;
                                continue;
                            }
                            match ipc.switch_monitor(sm.monitor_index) {
                                Ok(list) => {
                                    let is_lan = lan_direct_ev.load(Ordering::Acquire);
                                    let target_fps = resolve_effective_session_fps(
                                        fps_selection,
                                        is_lan,
                                        disp_mgr.active_monitor_refresh_hz(),
                                        client_refresh_hz,
                                        fallback_host_fps,
                                    );
                                    {
                                        let mut f = flow_ref.lock().unwrap();
                                        if fps_selection == HostFpsSelection::Auto {
                                            f.set_auto_ceiling_fps(target_fps, is_lan);
                                        } else {
                                            f.set_ceiling_fps(target_fps, true);
                                        }
                                        bitrate_atomic
                                            .store(f.target_bitrate_kbps(), Ordering::Release);
                                        let pacing = f.pre_encode_pacing(target_fps, is_lan);
                                        ev_pacing_us
                                            .store(pacing.min_interval_us, Ordering::Release);
                                    }
                                    let prev_target = *reconf_tx.borrow();
                                    if prev_target.fps != target_fps {
                                        let _ = reconf_tx.send(CaptureTarget {
                                            fps: target_fps,
                                            ..prev_target
                                        });
                                        ipc.announce_status_tx.send_modify(|st| {
                                            st.fps = target_fps;
                                        });
                                    }
                                    info!(
                                        monitor_index = list.active_index,
                                        total = list.monitors.len(),
                                        target_fps,
                                        "live-switched capture monitor"
                                    );
                                    let _ = handle.session().send_monitor_list(list).await;
                                }
                                Err(err) => {
                                    warn!(%err, requested = sm.monitor_index, "rejected SwitchMonitor");
                                    let list = ipc.current_monitor_list();
                                    let _ = handle.session().send_monitor_list(list).await;
                                }
                            }
                        }
                        SessionEvent::DisplayConfig(dc) => {
                            if preview_mode_ev.load(Ordering::Acquire) {
                                continue;
                            }
                            let prev = disp_mgr.current();
                            let prev_target = *reconf_tx.borrow();
                            let is_lan = lan_direct_ev.load(Ordering::Acquire);
                            let next_mode = if dc.fps == 0 {
                                HostFpsSelection::Max
                            } else {
                                HostFpsSelection::Fixed(dc.fps)
                            };
                            let resolved_fps = resolve_effective_session_fps(
                                next_mode,
                                is_lan,
                                disp_mgr.active_monitor_refresh_hz(),
                                client_refresh_hz,
                                fallback_host_fps,
                            );
                            let apply_dc = core_proto::DisplayConfig {
                                fps: resolved_fps,
                                ..dc
                            };
                            match disp_mgr.apply_config(apply_dc) {
                                Ok(next) => {
                                    let follow_native = dc.target_width == 0
                                        && dc.target_height == 0
                                        && !next.virtual_display;
                                    let cur_mon =
                                        ipc.active_monitor_index.load(Ordering::Acquire);
                                    let (w, h, scale_to_target) = if follow_native {
                                        let mon_dims = ipc
                                            .current_monitor_list()
                                            .monitors
                                            .into_iter()
                                            .find(|m| m.index == cur_mon)
                                            .map(|m| (m.width, m.height))
                                            .unwrap_or((next.target_width, next.target_height));
                                        (mon_dims.0, mon_dims.1, false)
                                    } else if (dc.target_width > 0 && dc.target_height > 0)
                                        || next.virtual_display
                                    {
                                        (next.target_width, next.target_height, true)
                                    } else {
                                        (
                                            prev_target.width,
                                            prev_target.height,
                                            prev_target.scale_to_target,
                                        )
                                    };
                                    let dims_changed = w != prev_target.width
                                        || h != prev_target.height
                                        || scale_to_target != prev_target.scale_to_target;
                                    let fps_changed =
                                        resolved_fps != prev_target.fps || next.fps != prev.fps;
                                    let virtual_changed = next.virtual_display != prev.virtual_display;
                                    let pure_privacy_toggle = next.privacy_screen != prev.privacy_screen
                                        && !dims_changed
                                        && !fps_changed
                                        && !virtual_changed;
                                    let is_true_noop = !dims_changed
                                        && !virtual_changed
                                        && resolved_fps == prev_target.fps
                                        && !(dc.fps == 0 && fps_selection != HostFpsSelection::Max);
                                    // WIN-06: Only mark user_display_override when explicit resolution
                                    // (including explicit follow-native 0x0) or virtual_display was
                                    // requested (or on LAN direct). Pure privacy toggles or true no-op
                                    // DisplayConfigs never reset QoS, bump media_epoch, or overwrite Auto FPS.
                                    if is_true_noop {
                                        if follow_native {
                                            manual_disp_ev.store(true, Ordering::Release);
                                        }
                                    } else if !pure_privacy_toggle {
                                        fps_selection = next_mode;
                                        let has_non_fps_change = dims_changed
                                            || virtual_changed
                                            || follow_native
                                            || (dc.target_width > 0 && dc.target_height > 0);
                                        if has_non_fps_change || is_lan {
                                            manual_disp_ev.store(true, Ordering::Release);
                                        }
                                        last_recovery_idr_at = None;
                                        media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                        {
                                            let mut f = flow_ref.lock().unwrap();
                                            f.set_ceiling_fps(resolved_fps, true);
                                            f.on_media_reconfigure();
                                            bitrate_atomic
                                                .store(f.target_bitrate_kbps(), Ordering::Release);
                                            let pacing = f.pre_encode_pacing(resolved_fps, is_lan);
                                            ev_pacing_us
                                                .store(pacing.min_interval_us, Ordering::Release);
                                        }
                                        let _ = reconf_tx.send(CaptureTarget {
                                            width: w,
                                            height: h,
                                            fps: resolved_fps,
                                            monitor_index: cur_mon,
                                            scale_to_target,
                                        });
                                        ipc.announce_status_tx.send_modify(|st| {
                                            st.width = w;
                                            st.height = h;
                                            st.fps = resolved_fps;
                                        });
                                        bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                    }
                                }
                                Err(err) => {
                                    warn!(%err, "rejected invalid DISPLAY_CONFIG");
                                }
                            }
                        }
                        SessionEvent::QualityConfig(qc) => {
                            if preview_mode_ev.load(Ordering::Acquire) {
                                continue;
                            }
                            let is_lan = lan_direct_ev.load(Ordering::Acquire);
                            let mut f = flow_ref.lock().unwrap();
                            let prev_br = f.target_bitrate_kbps();
                            if let Err(err) = f.apply_quality_config(qc) {
                                warn!(%err, "rejected invalid QUALITY_CONFIG");
                            } else {
                                let new_br = f.target_bitrate_kbps();
                                bitrate_atomic.store(new_br, Ordering::Release);
                                let pacing = f.pre_encode_pacing(240, is_lan);
                                ev_pacing_us.store(pacing.min_interval_us, Ordering::Release);
                                if new_br != prev_br {
                                    ev_quality_gen.fetch_add(1, Ordering::AcqRel);
                                    // Wake static-desktop capture immediately so HW MFTs that ignore
                                    // live `MeanBitRate` (e.g. Intel QSV) rebuild promptly.
                                    ev_vcfg_gen.fetch_add(1, Ordering::AcqRel);
                                }
                                let next_codec = match qc.prefer_codec {
                                    VideoCodec::Hevc
                                        if supports_hevc_ev.load(Ordering::Acquire)
                                            && allow_hevc_pref =>
                                    {
                                        VideoCodec::Hevc
                                    }
                                    _ => VideoCodec::H264,
                                };
                                let prev_raw =
                                    codec_ev.swap(codec_to_u8(next_codec), Ordering::AcqRel);
                                if prev_raw != codec_to_u8(next_codec) {
                                    info!(?next_codec, "switching encoder codec per QualityConfig");
                                    media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                    drop_p_gate.store(true, Ordering::Release);
                                    bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                                }
                            }
                        }
                        SessionEvent::Input(input_ev) => {
                            if preview_mode_ev.load(Ordering::Acquire) {
                                continue;
                            }
                            match ctrl.dispatch_input(&input_ev) {
                                Ok(Some(cursor_state)) => {
                                    // Coalesce cursor feedback off the event-dispatcher loop so
                                    // high-rate mouse moves never head-of-line block `IdrRequested`
                                    // or `MouseButton(UP)` draining.
                                    *pending_cursor_tx.lock().unwrap() = Some(cursor_state);
                                    cursor_notify_tx.notify_one();
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    debug!(%err, "input dispatch error");
                                }
                            }
                        }
                        SessionEvent::Clipboard(cb) => {
                            if preview_mode_ev.load(Ordering::Acquire) {
                                continue;
                            }
                            if let Err(err) = ctrl.dispatch_remote_clipboard(&cb) {
                                debug!(%err, "clipboard sync rejected");
                            }
                        }
                        SessionEvent::StatsUpdated(stats) => {
                            let now_ms = start_instant.elapsed().as_millis() as u64;
                            let current_path = stats
                                .active_transport
                                .map_or(stats.direct_path, |t| effective_direct_path(t, stats.direct_path));
                            let path_changed = connected.load(Ordering::Acquire)
                                && current_path != last_direct_path;
                            let is_lan = if path_changed {
                                let lan = current_path == DirectPathKind::LanDirect;
                                lan_direct_ev.store(lan, Ordering::Release);
                                lan
                            } else {
                                lan_direct_ev.load(Ordering::Acquire)
                            };
                            let mut fps_target_changed = false;
                            let is_prev_now = preview_mode_ev.load(Ordering::Acquire);
                            let mut f = flow_ref.lock().unwrap();
                            if path_changed {
                                last_direct_path = current_path;
                                if !is_prev_now {
                                    info!(
                                        prev = ?last_direct_path,
                                        next = ?current_path,
                                        "direct_path transitioned; updating QoS profile"
                                    );
                                    let target_fps = resolve_effective_session_fps(
                                        fps_selection,
                                        is_lan,
                                        disp_mgr.active_monitor_refresh_hz(),
                                        client_refresh_hz,
                                        fallback_host_fps,
                                    );
                                    f.apply_direct_path_profile(current_path);
                                    if fps_selection == HostFpsSelection::Auto {
                                        f.set_auto_ceiling_fps(target_fps, is_lan);
                                    } else {
                                        f.set_ceiling_fps(target_fps, true);
                                    }
                                    let prev_target = *reconf_tx.borrow();
                                    if prev_target.fps != target_fps {
                                        let _ = reconf_tx.send(CaptureTarget {
                                            fps: target_fps,
                                            ..prev_target
                                        });
                                        ipc.announce_status_tx.send_modify(|st| {
                                            st.fps = target_fps;
                                        });
                                        fps_target_changed = true;
                                    }
                                }
                            }
                            let decision = f.on_control_rtt_sample(stats.last_rtt_ms, now_ms);
                            rtt_atomic.store(f.ewma_rtt_ms(), Ordering::Release);
                            bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                            let pacing = f.pre_encode_pacing(240, is_lan);
                            ev_pacing_us.store(pacing.min_interval_us, Ordering::Release);
                            drop(f);
                            if fps_target_changed {
                                last_recovery_idr_at = None;
                                media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                drop_p_gate.store(true, Ordering::Release);
                                bump_vcfg_and_idr(&ev_vcfg_gen, &need_vcfg, &idr_flag);
                            }
                        }
                        _ => {}
                    }
                }
            }));

            // 5. Cursor Feedback, Cursor Shape, Monitor-List Push & Local Clipboard Poller Task
            let ctrl_poll = Arc::clone(&dispatcher);
            let connected_poll = Arc::clone(&session_connected);
            let connected_notify_poll = Arc::clone(&session_connected_notify);
            let preview_mode_poll = Arc::clone(&preview_mode);
            let ipc_poll = Arc::clone(&ipc_state);
            let supports_monitors_poll = Arc::clone(&client_supports_monitors);
            let supports_lock_poll = Arc::clone(&client_supports_lock_state);
            let host_locked_poll = Arc::clone(&host_locked_flag);
            let lock_guard_poll = Arc::clone(&lock_transition_guard_until_ms);
            let clock_poll = session_clock_epoch;
            let preview_dual_atlas_poll = Arc::clone(&preview_dual_atlas_req);
            let wake_poll = Arc::clone(&capture_wake);
            let last_lock_hint_poll = Arc::clone(&last_lock_hint);
            let dxgi_recovery_poll = Arc::clone(&force_dxgi_recovery_flag);
            let mon_notify_poll = Arc::clone(&monitor_list_notify);
            let dry_poll = dispatcher.is_dry_run();
            let mut shut_poll = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(40));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut clip_div: u8 = 0;
                let mut lock_div: u8 = 0;
                let mut last_sent_lock: Option<(bool, bool, u32)> = None;
                let lock_poll_busy = Arc::new(AtomicBool::new(false));
                let lock_poll_state: Arc<Mutex<Option<(bool, bool, bool)>>> = Arc::new(Mutex::new(None));
                loop {
                    if !connected_poll.load(Ordering::Acquire) {
                        last_sent_lock = None;
                        let conn_notified = connected_notify_poll.notified();
                        tokio::pin!(conn_notified);
                        conn_notified.as_mut().enable();
                        if connected_poll.load(Ordering::Acquire) {
                            continue;
                        }
                        tokio::select! {
                            biased;
                            res = shut_poll.changed() => {
                                if res.is_err() || *shut_poll.borrow() { break; }
                            }
                            _ = conn_notified => {}
                            _ = mon_notify_poll.notified() => {}
                            _ = cursor_notify.notified() => {}
                        }
                        continue;
                    }
                    tokio::select! {
                        biased;
                        res = shut_poll.changed() => {
                            if res.is_err() || *shut_poll.borrow() { break; }
                        }
                        _ = mon_notify_poll.notified() => {
                            if connected_poll.load(Ordering::Acquire)
                                && supports_monitors_poll.load(Ordering::Acquire)
                            {
                                let list = ipc_poll.current_monitor_list();
                                let _ = sess_poll.send_monitor_list(list).await;
                            }
                        }
                        _ = cursor_notify.notified() => {
                            if connected_poll.load(Ordering::Acquire) {
                                let maybe_cs = pending_cursor_state.lock().unwrap().take();
                                if let Some(cs) = maybe_cs {
                                    let _ = sess_poll.send_cursor_state(cs).await;
                                }
                            }
                        }
                        _ = tick.tick() => {
                            if !connected_poll.load(Ordering::Acquire) {
                                last_sent_lock = None;
                                continue;
                            }
                            if !preview_mode_poll.load(Ordering::Acquire) {
                                let maybe_cs = pending_cursor_state.lock().unwrap().take();
                                if let Some(cs) = maybe_cs {
                                    let _ = sess_poll.send_cursor_state(cs).await;
                                }
                                ctrl_poll.refresh_active_touches();
                                if let Some(cur) = ctrl_poll.poll_cursor_shape() {
                                    if let Some(image) = cur.image {
                                        let _ = sess_poll.send_cursor_image(image).await;
                                    }
                                    let _ = sess_poll.send_cursor_state(cur.state).await;
                                }
                                clip_div = clip_div.wrapping_add(1);
                                if clip_div.is_multiple_of(4) {
                                    if let Ok(Some(sync)) = ctrl_poll.poll_local_clipboard() {
                                        let _ = sess_poll.send_clipboard(sync).await;
                                    }
                                }
                            }
                            lock_div = lock_div.wrapping_add(1);
                            if lock_div.is_multiple_of(3) {
                                // Offload lock-state query so Tokio's event loop is never stalled,
                                // and always keep `host_locked_flag` fresh even before QueryLockState.
                                if !dry_poll
                                    && lock_poll_busy
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        )
                                        .is_ok()
                                {
                                    let busy_done = Arc::clone(&lock_poll_busy);
                                    let out_cell = Arc::clone(&lock_poll_state);
                                    let locked_flag_bg = Arc::clone(&host_locked_poll);
                                    let lock_guard_bg = Arc::clone(&lock_guard_poll);
                                    let clock_bg = clock_poll;
                                    tokio::task::spawn_blocking(move || {
                                        let os_locked = system_ops::is_session_locked();
                                        let now_ms = clock_bg.elapsed().as_millis() as u64;
                                        let guard_until = lock_guard_bg.load(Ordering::Acquire);
                                        let (locked, clear_guard) = resolve_polled_lock_state(
                                            os_locked,
                                            now_ms,
                                            guard_until,
                                        );
                                        if clear_guard {
                                            lock_guard_bg.store(0, Ordering::Release);
                                        }
                                        let svc_ready =
                                            system_ops::cached_service_status().pipe_ready;
                                        let prev_locked =
                                            locked_flag_bg.swap(locked, Ordering::AcqRel);
                                        *out_cell.lock().unwrap() = Some((locked, svc_ready, prev_locked));
                                        busy_done.store(false, Ordering::Release);
                                    });
                                } else if dry_poll {
                                    lock_guard_poll.store(0, Ordering::Release);
                                    let prev_locked = host_locked_poll.swap(false, Ordering::AcqRel);
                                    *lock_poll_state.lock().unwrap() = Some((false, false, prev_locked));
                                }
                                let polled = lock_poll_state.lock().unwrap().take();
                                if let Some((locked, svc_ready, prev_locked_global)) = polled {
                                    if locked {
                                        if !prev_locked_global {
                                            preview_dual_atlas_poll.store(false, Ordering::Release);
                                            update_announce_screen_state(
                                                &ipc_poll.announce_status_tx,
                                                true,
                                                HostScreenState::Locked,
                                            );
                                            ipc_poll
                                                .need_video_config_flag
                                                .store(true, Ordering::Release);
                                            ipc_poll
                                                .force_idr_flag
                                                .store(true, Ordering::Release);
                                            wake_poll.notify();
                                        }
                                        let list_now = ipc_poll.current_monitor_list();
                                        let primary_idx = primary_monitor_index(&list_now);
                                        if list_now.active_index != primary_idx {
                                            info!(
                                                from = list_now.active_index,
                                                to = primary_idx,
                                                "auto-switching capture back to primary unlock screen on lock"
                                            );
                                            if let Ok(updated) = ipc_poll.switch_monitor(primary_idx)
                                            {
                                                if supports_monitors_poll.load(Ordering::Acquire) {
                                                    let _ = sess_poll
                                                        .send_monitor_list(updated)
                                                        .await;
                                                }
                                            }
                                        }
                                    } else {
                                        *last_lock_hint_poll.lock().unwrap() = None;
                                    }
                                    if prev_locked_global && !locked {
                                        // Desktop just unlocked: stay on primary monitor, always
                                        // trigger fresh VideoConfig + IDR and immediate WGC -> DXGI
                                        // capture recovery even if client never polled QueryLockState.
                                        update_announce_screen_state(
                                            &ipc_poll.announce_status_tx,
                                            false,
                                            HostScreenState::Active,
                                        );
                                        if preview_mode_poll.load(Ordering::Acquire)
                                            && ipc_poll.current_monitor_list().monitors.len() >= 2
                                        {
                                            preview_dual_atlas_poll.store(true, Ordering::Release);
                                        }
                                        ipc_poll
                                            .need_video_config_flag
                                            .store(true, Ordering::Release);
                                        ipc_poll
                                            .force_idr_flag
                                            .store(true, Ordering::Release);
                                        dxgi_recovery_poll.store(true, Ordering::Release);
                                        wake_poll.notify();
                                        if supports_monitors_poll.load(Ordering::Acquire) {
                                            let list = ipc_poll.current_monitor_list();
                                            let _ = sess_poll.send_monitor_list(list).await;
                                        }
                                    }
                                    if supports_lock_poll.load(Ordering::Acquire) {
                                        let uipi_seq = ctrl_poll.uipi_blocked_seq();
                                        let tuple = (locked, svc_ready, uipi_seq);
                                        if last_sent_lock != Some(tuple) {
                                            last_sent_lock = Some(tuple);
                                            // Preserve error status_hint while still locked instead
                                            // of clobbering it on periodic poll updates.
                                            let status_hint = if locked {
                                                last_lock_hint_poll.lock().unwrap().clone()
                                            } else {
                                                None
                                            };
                                            let _ = sess_poll
                                                .send_host_lock_state(HostLockState {
                                                    locked,
                                                    service_ready: svc_ready,
                                                    status_hint,
                                                    uipi_blocked_seq: uipi_seq,
                                                })
                                                .await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }));
        }

        // 6. Localhost HTTP / IPC Server Task
        {
            let ipc = Arc::clone(&ipc_state);
            let shut = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                if let Err(err) = run_ipc_server(ipc_listener, ipc, shut).await {
                    warn!(%err, "IPC server terminated with error");
                }
            }));
        }

        Ok(Self {
            room_id,
            ipc_addr,
            ipc_state,
            host_handle,
            display_mgr,
            _display_power_watcher: display_power_watcher,
            cap_to_enc,
            enc_to_tx,
            audio_to_tx,
            session_connected,
            session_connected_notify,
            preview_watch_active,
            shutdown_flag,
            capture_wake,
            audio_wake,
            shutdown_tx,
            os_threads,
            async_tasks,
        })
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn ipc_addr(&self) -> SocketAddr {
        self.ipc_addr
    }

    pub fn ipc_token(&self) -> &str {
        self.ipc_state.ipc_token()
    }

    pub fn ipc_state(&self) -> &Arc<HostIpcState> {
        &self.ipc_state
    }

    pub fn host_handle(&self) -> Option<&HostHandle> {
        self.host_handle.as_ref()
    }

    pub fn restart_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.ipc_state.restart_notify)
    }

    pub fn exit_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.ipc_state.exit_notify)
    }

    pub fn show_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.ipc_state.show_notify)
    }

    pub async fn shutdown(mut self) {
        self.session_connected.store(false, Ordering::Release);
        self.preview_watch_active.store(false, Ordering::Release);
        self.shutdown_flag.store(true, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        self.capture_wake.notify();
        self.audio_wake.notify();
        self.session_connected_notify.notify_waiters();
        self.cap_to_enc.close();
        self.enc_to_tx.close();
        self.audio_to_tx.close();
        self.ipc_state.dispatcher.reset_session_caches();
        let _ = self.display_mgr.restore();
        if let Some(ref handle) = self.host_handle {
            handle.shutdown().await;
        }
        for t in self.os_threads.drain(..) {
            let _ = t.join();
        }
        for task in self.async_tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
        cleanup_ipc_token_if_matching(&self.ipc_state.data_dir, self.ipc_state.ipc_token());
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_thread(
    init_target: CaptureTarget,
    mode: crate::config::CaptureMode,
    allow_zero_copy_gpu: bool,
    mock_monitors: Vec<MonitorInfo>,
    mock_timeout_after_first: bool,
    cap_tx: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    connected: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
    media_epoch: Arc<AtomicU64>,
    ipc_need_vcfg: Arc<AtomicBool>,
    sender_need_vcfg: Arc<AtomicBool>,
    vcfg_req_gen: Arc<AtomicU64>,
    force_idr_flag: Arc<AtomicBool>,
    idr_in_pipeline: Arc<AtomicBool>,
    force_dxgi_recovery: Arc<AtomicBool>,
    host_locked: Arc<AtomicBool>,
    static_capture: Arc<AtomicBool>,
    ewma_rtt: Arc<AtomicU64>,
    _pacing_interval_us: Arc<AtomicU64>,
    preview_mode: Arc<AtomicBool>,
    preview_dual_atlas_req: Arc<AtomicBool>,
    preview_target_fps: Arc<AtomicU8>,
    dual_atlas_active: Arc<AtomicBool>,
    zero_copy_accepted: Arc<AtomicBool>,
    preview_watch_active: Arc<AtomicBool>,
    preview_policy_epoch: Arc<AtomicU64>,
    display_power_state: Arc<AtomicU8>,
    disp_mgr: Arc<dyn DisplayManager>,
    announce_status_tx: watch::Sender<HostAnnounceStatus>,
    preview_enc_tx: std::sync::mpsc::SyncSender<PreviewEncodeJob>,
    reconf_rx: &mut watch::Receiver<CaptureTarget>,
    shutdown_rx: watch::Receiver<bool>,
    shutdown_flag: Arc<AtomicBool>,
    capture_wake: Arc<CaptureWakeSignal>,
) {
    const INITIAL_FRAME_REINIT_TIMEOUT: Duration = Duration::from_millis(400);
    const PREVIEW_INTERVAL: Duration = Duration::from_millis(1_500);
    const MONITOR_LIST_CACHE_TTL: Duration = Duration::from_secs(2);
    const MAX_ATLAS_BUF_POOL: usize = 3;
    os_timing::elevate_capture_thread();
    let sleeper = os_timing::HighResSleeper::new();
    let mut boost_guard: Option<os_timing::SessionBoostGuard> = None;
    let mut next_deadline: Option<Instant> = None;

    let mut capturer: Option<AutoCapturer> = None;
    let mut idle_extra_capturers: Vec<(u32, Option<AutoCapturer>, Option<CapturedFrame>)> =
        Vec::new();
    let mut cached_monitors: Option<(Instant, Vec<MonitorInfo>)> = None;
    let get_cached_monitors = |cache: &mut Option<(Instant, Vec<MonitorInfo>)>,
                               max_count: usize|
     -> Vec<MonitorInfo> {
        if mode == crate::config::CaptureMode::Mock {
            let mut list = mock_monitors.clone();
            list.sort_by_key(|m| m.index);
            list.truncate(max_count);
            return list;
        }
        let fresh = cache
            .as_ref()
            .filter(|(t, _)| t.elapsed() < MONITOR_LIST_CACHE_TTL)
            .map(|(_, list)| list.clone());
        let mut list = fresh.unwrap_or_else(|| {
            let enumerated = crate::capture::enumerate_monitors();
            *cache = Some((Instant::now(), enumerated.clone()));
            enumerated
        });
        list.sort_by_key(|m| m.index);
        list.truncate(max_count);
        list
    };
    let mut winlogon_reader: Option<crate::winlogon_capture::WinlogonShmReader> = None;
    let mut was_host_locked = false;
    let mut last_winlogon_ping: Option<Instant> = None;
    let mut last_preview_watch = false;
    let mut seen_preview_policy_epoch = preview_policy_epoch.load(Ordering::Acquire);
    let mut last_preview_sent_at: Option<Instant> = None;
    let mut last_preview_hash: u64 = 0;
    let mut last_preview_state = HostScreenState::Unknown;
    let mut last_preview_locked = false;
    let mut last_atlas_hash: u64 = 0;
    let mut atlas_buf_pool: Vec<Arc<Vec<u8>>> = Vec::with_capacity(3);
    let mut atlas_x_spans: Vec<(usize, usize, u32)> =
        Vec::with_capacity(preview_atlas::PREVIEW_DUAL_ATLAS_W as usize);
    let mut atlas_partial_ticks: u32 = 0;
    let mut idle_no_frame_count: u8 = 0;
    let mut idle_partial_multi_ticks: u32 = 0;
    let mut idle_capturer_grace_until: Option<Instant> = None;
    let mut target = CaptureTarget {
        width: (init_target.width.max(2) & !1).max(2),
        height: (init_target.height.max(2) & !1).max(2),
        fps: init_target.fps.max(1),
        monitor_index: init_target.monitor_index,
        scale_to_target: init_target.scale_to_target,
    };
    let mut last_static = static_capture.load(Ordering::Acquire);
    let mut last_bounds = *capture_bounds.read().unwrap();
    let mut last_frame: Option<CapturedFrame> = None;
    let mut last_resend_at: Option<Instant> = None;
    let mut no_frame_since: Option<Instant> = None;
    let mut seen_gen = session_gen.load(Ordering::Acquire);
    let mut seen_epoch = media_epoch.load(Ordering::Acquire);
    let mut seen_vcfg_gen = 0u64;
    let mut resend_seq: u64 = 0;

    while !shutdown_flag.load(Ordering::Acquire) && !*shutdown_rx.borrow() {
        if reconf_rx.has_changed().unwrap_or(false) {
            let next_raw = *reconf_rx.borrow_and_update();
            let next = CaptureTarget {
                width: (next_raw.width.max(2) & !1).max(2),
                height: (next_raw.height.max(2) & !1).max(2),
                fps: next_raw.fps.max(1),
                monitor_index: next_raw.monitor_index,
                scale_to_target: next_raw.scale_to_target,
            };
            let monitor_changed = next.monitor_index != target.monitor_index;
            let dims_changed = next.width != target.width || next.height != target.height;
            target = next;
            if monitor_changed {
                // Invalidate cached frame immediately so the previous monitor's frame is NEVER
                // re-emitted as the newly selected monitor.
                cached_monitors = None;
                last_frame = None;
                last_resend_at = None;
                no_frame_since = None;
                capturer = None;
                cap_tx.clear();
            } else {
                if dims_changed {
                    // Only discard cached frame in Mock mode where MockCapturer regenerates frames
                    // at target dimensions; on live DXGI/WGC monitors the physical screen did not
                    // change, so preserving `last_frame` enables instant (<200ms) GPU-scaled
                    // resolution switches even on a completely static desktop!
                    if mode == crate::config::CaptureMode::Mock {
                        last_frame = None;
                    }
                    last_resend_at = None;
                }
                if let Some(ref mut c) = capturer {
                    let _ = c.set_target_mode(target.width, target.height, target.fps);
                }
            }
        }

        let watch_on = preview_watch_active.load(Ordering::Acquire);
        let cur_policy_epoch = preview_policy_epoch.load(Ordering::Acquire);
        if watch_on != last_preview_watch {
            last_preview_watch = watch_on;
            cached_monitors = None;
            last_preview_sent_at = None;
            last_preview_hash = 0;
            last_preview_state = HostScreenState::Unknown;
            idle_no_frame_count = 0;
            idle_partial_multi_ticks = 0;
        }
        if cur_policy_epoch != seen_preview_policy_epoch {
            seen_preview_policy_epoch = cur_policy_epoch;
            last_preview_hash = 0;
        }

        if !connected.load(Ordering::Acquire) {
            boost_guard = None;
            next_deadline = None;
            last_resend_at = None;
            no_frame_since = None;
            if !watch_on {
                idle_no_frame_count = 0;
                idle_extra_capturers.clear();
                atlas_buf_pool.clear();
                if winlogon_reader.take().is_some() || was_host_locked {
                    system_ops::stop_winlogon_capture();
                    was_host_locked = false;
                    last_winlogon_ping = None;
                }
                // WIN-03: Keep primary capturer warm for 5 seconds when idle so card-tap connect
                // transitions don't pay DXGI teardown + cold re-init (~100-300ms).
                if mode != crate::config::CaptureMode::Mock && capturer.is_some() {
                    if let Some(ref mut c) = capturer {
                        c.set_zero_copy_gpu(false);
                    }
                    let deadline =
                        *idle_capturer_grace_until.get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
                    if Instant::now() < deadline {
                        capture_wake.wait_idle_timeout(
                            deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(250)),
                            &connected,
                            &preview_watch_active,
                            &shutdown_flag,
                        );
                        continue;
                    }
                    capturer = None;
                    last_frame = None;
                }
                idle_capturer_grace_until = None;
                capture_wake.wait_while_idle(&connected, &preview_watch_active, &shutdown_flag);
                continue;
            }
            idle_capturer_grace_until = None;

            // Out-of-session real-time preview loop (only active while a watcher has the Devices tab open).
            let emit_meta = |state: HostScreenState,
                             locked: bool,
                             last_st: &mut HostScreenState,
                             last_lk: &mut bool,
                             last_at: &mut Option<Instant>,
                             last_hash: &mut u64| {
                if *last_st != state || *last_lk != locked || last_at.is_none() {
                    update_announce_screen_state(&announce_status_tx, locked, state);
                    let _ = preview_enc_tx.try_send(PreviewEncodeJob::MetadataOnly {
                        screen_state: state,
                        locked,
                        width: target.width,
                        height: target.height,
                    });
                    *last_st = state;
                    *last_lk = locked;
                    *last_at = Some(Instant::now());
                    *last_hash = 0;
                }
            };

            if disp_mgr.current().privacy_screen {
                idle_extra_capturers.clear();
                let locked = mode != crate::config::CaptureMode::Mock && system_ops::is_session_locked();
                emit_meta(
                    HostScreenState::PrivacyBlackout,
                    locked,
                    &mut last_preview_state,
                    &mut last_preview_locked,
                    &mut last_preview_sent_at,
                    &mut last_preview_hash,
                );
                capture_wake.wait_preview_interval(
                    PREVIEW_INTERVAL,
                    &connected,
                    &preview_watch_active,
                    &shutdown_flag,
                );
                continue;
            }

            if display_power_state.load(Ordering::Acquire) == 0 {
                idle_extra_capturers.clear();
                if winlogon_reader.take().is_some() || was_host_locked {
                    system_ops::stop_winlogon_capture();
                    was_host_locked = false;
                    last_winlogon_ping = None;
                }
                if mode != crate::config::CaptureMode::Mock && capturer.is_some() {
                    capturer = None;
                    last_frame = None;
                }
                let locked = mode != crate::config::CaptureMode::Mock && system_ops::is_session_locked();
                emit_meta(
                    HostScreenState::ScreenOff,
                    locked,
                    &mut last_preview_state,
                    &mut last_preview_locked,
                    &mut last_preview_sent_at,
                    &mut last_preview_hash,
                );
                capture_wake.wait_preview_interval(
                    PREVIEW_INTERVAL,
                    &connected,
                    &preview_watch_active,
                    &shutdown_flag,
                );
                continue;
            }

            let locked = mode != crate::config::CaptureMode::Mock && system_ops::is_session_locked();
            if locked {
                idle_extra_capturers.clear();
                if !was_host_locked {
                    was_host_locked = true;
                    capturer = None;
                    last_frame = None;
                    last_winlogon_ping = None;
                }
                update_announce_screen_state(&announce_status_tx, true, HostScreenState::Locked);
                if system_ops::cached_service_status().pipe_ready {
                    if last_winlogon_ping.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                        let _ = system_ops::ensure_winlogon_capture_active();
                        last_winlogon_ping = Some(Instant::now());
                    }
                    if winlogon_reader.is_none() {
                        winlogon_reader = crate::winlogon_capture::WinlogonShmReader::open();
                    }
                    let mut got_frame = None;
                    if let Some(ref mut reader) = winlogon_reader {
                        let retries = if last_frame.is_none() { 5 } else { 1 };
                        for attempt in 0..retries {
                            if let Some((f, _)) = reader.poll_latest_frame() {
                                got_frame = Some(f);
                                break;
                            }
                            if attempt + 1 < retries {
                                std::thread::sleep(Duration::from_millis(60));
                            }
                        }
                    }
                    if let Some(frame) = got_frame {
                        idle_no_frame_count = 0;
                        let frame_hash = frame.frame_hash;
                        last_frame = Some(frame.clone());
                        if frame_hash != last_preview_hash
                            || last_preview_state != HostScreenState::Locked
                            || !last_preview_locked
                        {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::Frame {
                                frame,
                                screen_state: HostScreenState::Locked,
                                locked: true,
                            });
                            last_preview_hash = frame_hash;
                            last_preview_state = HostScreenState::Locked;
                            last_preview_locked = true;
                            last_preview_sent_at = Some(Instant::now());
                        }
                    } else if let Some(ref cached) = last_frame {
                        if last_preview_state != HostScreenState::Locked || !last_preview_locked {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::Frame {
                                frame: cached.clone(),
                                screen_state: HostScreenState::Locked,
                                locked: true,
                            });
                            last_preview_hash = cached.frame_hash;
                            last_preview_state = HostScreenState::Locked;
                            last_preview_locked = true;
                            last_preview_sent_at = Some(Instant::now());
                        }
                    } else {
                        idle_no_frame_count = idle_no_frame_count.saturating_add(1);
                        if idle_no_frame_count >= 2 {
                            emit_meta(
                                HostScreenState::Locked,
                                true,
                                &mut last_preview_state,
                                &mut last_preview_locked,
                                &mut last_preview_sent_at,
                                &mut last_preview_hash,
                            );
                        }
                    }
                } else {
                    emit_meta(
                        HostScreenState::Locked,
                        true,
                        &mut last_preview_state,
                        &mut last_preview_locked,
                        &mut last_preview_sent_at,
                        &mut last_preview_hash,
                    );
                }
                capture_wake.wait_preview_interval(
                    PREVIEW_INTERVAL,
                    &connected,
                    &preview_watch_active,
                    &shutdown_flag,
                );
                continue;
            }

            if was_host_locked || winlogon_reader.is_some() {
                was_host_locked = false;
                last_winlogon_ping = None;
                winlogon_reader = None;
                system_ops::stop_winlogon_capture();
                last_frame = None;
            }

            if capturer.is_none() {
                let init_res = if mode == crate::config::CaptureMode::Mock {
                    let bounds = mock_monitors
                        .iter()
                        .find(|m| m.index == target.monitor_index)
                        .map(|m| {
                            CaptureBounds::from_rect(
                                m.left,
                                m.top,
                                m.left.saturating_add(m.width as i32),
                                m.top.saturating_add(m.height as i32),
                            )
                        })
                        .unwrap_or_else(|| CaptureBounds::from_dimensions(target.width, target.height));
                    AutoCapturer::new_mock_with_options(
                        target.width,
                        target.height,
                        target.fps,
                        bounds,
                        target.monitor_index,
                        mock_timeout_after_first,
                    )
                } else {
                    AutoCapturer::new_for_monitor(
                        target.width,
                        target.height,
                        target.fps,
                        mode,
                        target.monitor_index,
                    )
                };
                match init_res {
                    Ok(c) => {
                        capturer = Some(c);
                    }
                    Err(err) => {
                        debug!(%err, "idle preview capturer unavailable");
                        idle_no_frame_count = idle_no_frame_count.saturating_add(1);
                        if idle_no_frame_count >= 2 {
                            emit_meta(
                                HostScreenState::ScreenOff,
                                false,
                                &mut last_preview_state,
                                &mut last_preview_locked,
                                &mut last_preview_sent_at,
                                &mut last_preview_hash,
                            );
                        }
                        capture_wake.wait_preview_interval(
                            PREVIEW_INTERVAL,
                            &connected,
                            &preview_watch_active,
                            &shutdown_flag,
                        );
                        continue;
                    }
                }
            }

            let idle_monitors =
                get_cached_monitors(&mut cached_monitors, preview::MAX_MULTI_PREVIEW_MONITORS);

            if idle_monitors.len() >= 2 {
                // Capture primary target monitor via `capturer` (keeping cached `last_frame` on static desktop).
                let target_meta = idle_monitors
                    .iter()
                    .find(|m| m.index == target.monitor_index)
                    .cloned();
                let mut target_frame_out: Option<CapturedFrame> = None;
                if let Some(ref mut c) = capturer {
                    c.set_zero_copy_gpu(false);
                    match c.capture_next() {
                        Ok(Some(frame)) => {
                            last_frame = Some(frame.clone());
                            target_frame_out = Some(frame);
                        }
                        Ok(None) => {
                            target_frame_out = materialize_cpu_frame_cached(&mut last_frame);
                        }
                        Err(err) => {
                            debug!(%err, monitor_index = target.monitor_index, "idle multi-preview capture error");
                            capturer = None;
                            target_frame_out = materialize_cpu_frame_cached(&mut last_frame);
                        }
                    }
                }

                // Prune extra capturers for monitors that vanished or match `target.monitor_index`.
                idle_extra_capturers.retain(|(idx, _, _)| {
                    *idx != target.monitor_index && idle_monitors.iter().any(|m| m.index == *idx)
                });

                let mut collected: Vec<preview::MonitorPreviewInput> =
                    Vec::with_capacity(idle_monitors.len());
                if let (Some(tm), Some(tf)) = (target_meta, target_frame_out) {
                    collected.push(preview::MonitorPreviewInput {
                        monitor_index: tm.index,
                        is_primary: tm.is_primary,
                        orig_width: tm.width,
                        orig_height: tm.height,
                        frame: tf,
                    });
                }

                for mon in idle_monitors
                    .iter()
                    .filter(|m| m.index != target.monitor_index)
                {
                    let pos = match idle_extra_capturers
                        .iter()
                        .position(|(idx, _, _)| *idx == mon.index)
                    {
                        Some(p) => p,
                        None => {
                            idle_extra_capturers.push((mon.index, None, None));
                            idle_extra_capturers.len() - 1
                        }
                    };
                    let entry = &mut idle_extra_capturers[pos];
                    if entry.1.is_none() {
                        let init_extra = if mode == crate::config::CaptureMode::Mock {
                            let bounds = CaptureBounds::from_rect(
                                mon.left,
                                mon.top,
                                mon.left.saturating_add(mon.width as i32),
                                mon.top.saturating_add(mon.height as i32),
                            );
                            AutoCapturer::new_mock_with_options(
                                mon.width,
                                mon.height,
                                target.fps,
                                bounds,
                                mon.index,
                                mock_timeout_after_first,
                            )
                        } else {
                            AutoCapturer::new_for_monitor(
                                mon.width,
                                mon.height,
                                target.fps,
                                mode,
                                mon.index,
                            )
                        };
                        match init_extra {
                            Ok(c) => entry.1 = Some(c),
                            Err(err) => {
                                debug!(%err, monitor_index = mon.index, "idle extra preview capturer unavailable");
                            }
                        }
                    }
                    let mut extra_frame_out: Option<CapturedFrame> = None;
                    if let Some(ref mut ec) = entry.1 {
                        let warmup_attempts = if entry.2.is_none() { 6 } else { 1 };
                        let mut extra_result: Option<CapturedFrame> = None;
                        for attempt in 0..warmup_attempts {
                            if attempt > 0 {
                                if connected.load(Ordering::Acquire)
                                    || shutdown_flag.load(Ordering::Acquire)
                                    || *shutdown_rx.borrow()
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            match ec.capture_next() {
                                Ok(Some(f)) => {
                                    entry.2 = Some(f.clone());
                                    extra_result = Some(f);
                                    break;
                                }
                                Ok(None) => {
                                    extra_result = entry.2.clone();
                                }
                                Err(err) => {
                                    debug!(%err, monitor_index = mon.index, "idle extra preview capture error");
                                    entry.1 = None;
                                    extra_result = entry.2.clone();
                                    break;
                                }
                            }
                        }
                        extra_frame_out = extra_result;
                    }
                    if let Some(ef) = extra_frame_out {
                        collected.push(preview::MonitorPreviewInput {
                            monitor_index: mon.index,
                            is_primary: mon.is_primary,
                            orig_width: mon.width,
                            orig_height: mon.height,
                            frame: ef,
                        });
                    }
                }

                if !collected.is_empty() {
                    if collected.len() < idle_monitors.len() && idle_partial_multi_ticks < 3 {
                        idle_partial_multi_ticks += 1;
                        debug!(
                            collected = collected.len(),
                            expected = idle_monitors.len(),
                            tick = idle_partial_multi_ticks,
                            "suppressing partial idle multi-monitor preview while secondary warms up"
                        );
                        capture_wake.wait_preview_interval(
                            Duration::from_millis(250),
                            &connected,
                            &preview_watch_active,
                            &shutdown_flag,
                        );
                        continue;
                    }
                    if collected.len() >= idle_monitors.len() {
                        idle_partial_multi_ticks = 0;
                    }
                    collected.sort_by_key(|m| m.monitor_index);
                    idle_no_frame_count = 0;
                    let combined_hash = combine_preview_hashes(&collected);
                    if combined_hash != last_preview_hash
                        || last_preview_state != HostScreenState::Active
                        || last_preview_locked
                    {
                        let _ = preview_enc_tx.try_send(PreviewEncodeJob::MultiFrame {
                            frames: collected,
                            screen_state: HostScreenState::Active,
                            locked: false,
                        });
                        last_preview_hash = combined_hash;
                        last_preview_state = HostScreenState::Active;
                        last_preview_locked = false;
                        last_preview_sent_at = Some(Instant::now());
                        update_announce_screen_state(
                            &announce_status_tx,
                            false,
                            HostScreenState::Active,
                        );
                    }
                } else {
                    idle_no_frame_count = idle_no_frame_count.saturating_add(1);
                    if idle_no_frame_count >= 2 {
                        emit_meta(
                            HostScreenState::ScreenOff,
                            false,
                            &mut last_preview_state,
                            &mut last_preview_locked,
                            &mut last_preview_sent_at,
                            &mut last_preview_hash,
                        );
                    }
                }

                capture_wake.wait_preview_interval(
                    PREVIEW_INTERVAL,
                    &connected,
                    &preview_watch_active,
                    &shutdown_flag,
                );
                continue;
            }

            idle_extra_capturers.clear();
            atlas_buf_pool.clear();
            if let Some(ref mut c) = capturer {
                c.set_zero_copy_gpu(false);
                match c.capture_next() {
                    Ok(Some(frame)) => {
                        idle_no_frame_count = 0;
                        let frame_hash = frame.frame_hash;
                        last_frame = Some(frame.clone());
                        if frame_hash != last_preview_hash
                            || last_preview_state != HostScreenState::Active
                            || last_preview_locked
                        {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::Frame {
                                frame,
                                screen_state: HostScreenState::Active,
                                locked: false,
                            });
                            last_preview_hash = frame_hash;
                            last_preview_state = HostScreenState::Active;
                            last_preview_locked = false;
                            last_preview_sent_at = Some(Instant::now());
                            update_announce_screen_state(
                                &announce_status_tx,
                                false,
                                HostScreenState::Active,
                            );
                        }
                    }
                    Ok(None) => {
                        if let Some(cached) = materialize_cpu_frame_cached(&mut last_frame) {
                            if last_preview_state != HostScreenState::Active || last_preview_locked
                            {
                                let _ = preview_enc_tx.try_send(PreviewEncodeJob::Frame {
                                    frame: cached.clone(),
                                    screen_state: HostScreenState::Active,
                                    locked: false,
                                });
                                last_preview_hash = cached.frame_hash;
                                last_preview_state = HostScreenState::Active;
                                last_preview_locked = false;
                                last_preview_sent_at = Some(Instant::now());
                                update_announce_screen_state(
                                    &announce_status_tx,
                                    false,
                                    HostScreenState::Active,
                                );
                            }
                        } else {
                            idle_no_frame_count = idle_no_frame_count.saturating_add(1);
                            if idle_no_frame_count >= 2 {
                                emit_meta(
                                    HostScreenState::ScreenOff,
                                    false,
                                    &mut last_preview_state,
                                    &mut last_preview_locked,
                                    &mut last_preview_sent_at,
                                    &mut last_preview_hash,
                                );
                            }
                        }
                    }
                    Err(err) => {
                        debug!(%err, "idle preview capture error");
                        capturer = None;
                        idle_no_frame_count = idle_no_frame_count.saturating_add(1);
                        if idle_no_frame_count >= 2 {
                            emit_meta(
                                HostScreenState::ScreenOff,
                                false,
                                &mut last_preview_state,
                                &mut last_preview_locked,
                                &mut last_preview_sent_at,
                                &mut last_preview_hash,
                            );
                        }
                    }
                }
            }

            capture_wake.wait_preview_interval(
                PREVIEW_INTERVAL,
                &connected,
                &preview_watch_active,
                &shutdown_flag,
            );
            continue;
        }
        let in_preview_mode = preview_mode.load(Ordering::Acquire);
        if in_preview_mode {
            boost_guard = None;
            if disp_mgr.current().privacy_screen || display_power_state.load(Ordering::Acquire) == 0 {
                idle_extra_capturers.clear();
                last_atlas_hash = 0;
                sleeper.sleep_until(Instant::now() + Duration::from_millis(250));
                continue;
            }
        } else {
            if !idle_extra_capturers.is_empty() {
                idle_extra_capturers.clear();
            }
            if dual_atlas_active.swap(false, Ordering::AcqRel) {
                atlas_buf_pool.clear();
                last_frame = None;
                last_atlas_hash = 0;
                last_resend_at = None;
                cap_tx.clear();
                media_epoch.fetch_add(1, Ordering::AcqRel);
                bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
            }
            if boost_guard.is_none() && mode != crate::config::CaptureMode::Mock {
                boost_guard = Some(os_timing::SessionBoostGuard::acquire());
            }
        }

        // On-demand live `winsta0\Winlogon` capture bridge via RelayDesktopService shared memory.
        let currently_locked = mode != crate::config::CaptureMode::Mock
            && host_locked.load(Ordering::Acquire)
            && system_ops::cached_service_status().pipe_ready;
        if currently_locked {
            if dual_atlas_active.swap(false, Ordering::AcqRel) {
                idle_extra_capturers.clear();
                last_frame = None;
                last_atlas_hash = 0;
                last_resend_at = None;
                cap_tx.clear();
                media_epoch.fetch_add(1, Ordering::AcqRel);
                bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
            }
            if !was_host_locked {
                was_host_locked = true;
                capturer = None;
                last_frame = None;
                last_resend_at = None;
                no_frame_since = None;
                last_winlogon_ping = None;
            }
            let ping_interval = if last_frame.is_some() {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(250)
            };
            if last_winlogon_ping.is_none_or(|t| t.elapsed() >= ping_interval)
                && (last_frame.is_some() || system_ops::is_session_locked())
            {
                let _ = system_ops::ensure_winlogon_capture_active();
                last_winlogon_ping = Some(Instant::now());
            }
            if winlogon_reader.is_none() {
                winlogon_reader = crate::winlogon_capture::WinlogonShmReader::open();
            }
            if let Some(ref mut reader) = winlogon_reader {
                if let Some((frame, bounds)) = reader.poll_latest_frame() {
                    if bounds != last_bounds {
                        *capture_bounds.write().unwrap() = bounds;
                        last_bounds = bounds;
                        info!(?bounds, "winlogon capture bounds updated");
                    }
                    resend_seq = frame.seq;
                    last_frame = Some(frame.clone());
                    last_resend_at = None;
                    if watch_on
                        && (last_preview_sent_at.is_none_or(|t| t.elapsed() >= PREVIEW_INTERVAL)
                            || last_preview_state != HostScreenState::Locked
                            || !last_preview_locked)
                        && (frame.frame_hash != last_preview_hash
                            || last_preview_state != HostScreenState::Locked
                            || !last_preview_locked)
                    {
                        if disp_mgr.current().privacy_screen {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::MetadataOnly {
                                screen_state: HostScreenState::PrivacyBlackout,
                                locked: true,
                                width: frame.width,
                                height: frame.height,
                            });
                            last_preview_state = HostScreenState::PrivacyBlackout;
                        } else {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::Frame {
                                frame: frame.clone(),
                                screen_state: HostScreenState::Locked,
                                locked: true,
                            });
                            last_preview_state = HostScreenState::Locked;
                        }
                        last_preview_hash = frame.frame_hash;
                        last_preview_locked = true;
                        last_preview_sent_at = Some(Instant::now());
                    }
                    drain_ipc_vcfg(&ipc_need_vcfg, &vcfg_req_gen, &sender_need_vcfg);
                    seen_gen = session_gen.load(Ordering::Acquire);
                    seen_epoch = media_epoch.load(Ordering::Acquire);
                    seen_vcfg_gen = vcfg_req_gen.load(Ordering::Acquire);
                    if cap_tx.push(frame).is_err() {
                        break;
                    }
                } else {
                    drain_ipc_vcfg(&ipc_need_vcfg, &vcfg_req_gen, &sender_need_vcfg);
                    let cur_gen = session_gen.load(Ordering::Acquire);
                    let cur_epoch = media_epoch.load(Ordering::Acquire);
                    let cur_vcfg_gen = vcfg_req_gen.load(Ordering::Acquire);
                    let boundary_changed = cur_gen != seen_gen
                        || cur_epoch != seen_epoch
                        || cur_vcfg_gen != seen_vcfg_gen;
                    let flush_pipe = if last_frame.is_some() {
                        idr_in_pipeline.swap(false, Ordering::AcqRel)
                    } else {
                        false
                    };
                    let wants_keyframe =
                        boundary_changed || flush_pipe || force_idr_flag.load(Ordering::Acquire);
                    if wants_keyframe {
                        let static_idr_cooldown = Duration::from_millis(
                            static_idr_resend_cooldown_ms(ewma_rtt.load(Ordering::Acquire)),
                        );
                        let cooldown_elapsed = boundary_changed
                            || flush_pipe
                            || last_resend_at
                                .is_none_or(|t| t.elapsed() >= static_idr_cooldown);
                        if cooldown_elapsed {
                            if let Some(ref cached) = last_frame {
                                resend_seq = resend_seq.saturating_add(1);
                                let mut replay = cached.clone();
                                replay.seq = resend_seq;
                                replay.timestamp_us = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_micros()
                                    as u64;
                                seen_gen = cur_gen;
                                seen_epoch = cur_epoch;
                                seen_vcfg_gen = cur_vcfg_gen;
                                if !flush_pipe {
                                    last_resend_at = Some(Instant::now());
                                }
                                if cap_tx.push(replay).is_err() {
                                    break;
                                }
                                if flush_pipe {
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            let lock_wait = if last_frame.is_some() {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(35)
            };
            sleeper.sleep_until(Instant::now() + lock_wait);
            continue;
        } else if was_host_locked {
            // Desktop just unlocked: tear down Winlogon bridge and re-acquire DXGI cleanly.
            was_host_locked = false;
            last_winlogon_ping = None;
            winlogon_reader = None;
            system_ops::stop_winlogon_capture();
            last_frame = None;
            last_resend_at = None;
            capturer = None;
            bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
            force_dxgi_recovery.store(true, Ordering::Release);
        }

        if capturer.is_none() {
            let init_res = if mode == crate::config::CaptureMode::Mock {
                let bounds = mock_monitors
                    .iter()
                    .find(|m| m.index == target.monitor_index)
                    .map(|m| {
                        CaptureBounds::from_rect(
                            m.left,
                            m.top,
                            m.left.saturating_add(m.width as i32),
                            m.top.saturating_add(m.height as i32),
                        )
                    })
                    .unwrap_or_else(|| CaptureBounds::from_dimensions(target.width, target.height));
                AutoCapturer::new_mock_with_options(
                    target.width,
                    target.height,
                    target.fps,
                    bounds,
                    target.monitor_index,
                    mock_timeout_after_first,
                )
            } else {
                AutoCapturer::new_for_monitor(
                    target.width,
                    target.height,
                    target.fps,
                    mode,
                    target.monitor_index,
                )
            };
            match init_res {
                Ok(mut c) => {
                    zero_copy_accepted.store(true, Ordering::Release);
                    last_static = static_capture.load(Ordering::Acquire);
                    c.set_static_mode(last_static);
                    let bounds = c.capture_bounds();
                    *capture_bounds.write().unwrap() = bounds;
                    last_bounds = bounds;
                    no_frame_since = Some(Instant::now());
                    info!(
                        capturer = c.name(),
                        monitor_index = target.monitor_index,
                        dims = ?c.dimensions(),
                        ?bounds,
                        "capture initialized"
                    );
                    capturer = Some(c);
                }
                Err(err) => {
                    warn!(monitor_index = target.monitor_index, %err, "capture init unavailable; retrying");
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }

        let tick_start = Instant::now();
        let fps = if in_preview_mode {
            preview_target_fps.load(Ordering::Acquire).clamp(5, 24) as u64
        } else {
            target.fps.max(1) as u64
        };
        let base_period_us = (1_000_000 / fps).max(1_000);
        let frame_period = Duration::from_micros(base_period_us.min(200_000));

        // Dual-monitor live preview atlas path (single 832x1024 stacked stream, 0 kbps static).
        if in_preview_mode && preview_dual_atlas_req.load(Ordering::Acquire) {
            let preview_monitors = get_cached_monitors(&mut cached_monitors, 2);
            if preview_monitors.len() >= 2 {
                let target_meta = preview_monitors
                    .iter()
                    .find(|m| m.index == target.monitor_index)
                    .cloned();
                let mut target_frame_out: Option<CapturedFrame> = None;
                if let Some(ref mut c) = capturer {
                    c.set_zero_copy_gpu(false);
                    let primary_warmup = if last_frame.is_none() { 4 } else { 1 };
                    for attempt in 0..primary_warmup {
                        if attempt > 0 {
                            std::thread::sleep(Duration::from_millis(16));
                        }
                        match c.capture_next() {
                            Ok(Some(frame)) => {
                                last_frame = Some(frame.clone());
                                target_frame_out = Some(frame);
                                break;
                            }
                            Ok(None) => {
                                target_frame_out = materialize_cpu_frame_cached(&mut last_frame);
                            }
                            Err(err) => {
                                debug!(%err, monitor_index = target.monitor_index, "live preview atlas primary capture error");
                                capturer = None;
                                target_frame_out = materialize_cpu_frame_cached(&mut last_frame);
                                break;
                            }
                        }
                    }
                }
                idle_extra_capturers.retain(|(idx, _, _)| {
                    *idx != target.monitor_index && preview_monitors.iter().any(|m| m.index == *idx)
                });
                let mut collected: Vec<(u32, CapturedFrame)> = Vec::with_capacity(2);
                if let (Some(tm), Some(tf)) = (target_meta, target_frame_out) {
                    collected.push((tm.index, tf));
                }
                for mon in preview_monitors
                    .iter()
                    .filter(|m| m.index != target.monitor_index)
                {
                    let pos = match idle_extra_capturers
                        .iter()
                        .position(|(idx, _, _)| *idx == mon.index)
                    {
                        Some(p) => p,
                        None => {
                            idle_extra_capturers.push((mon.index, None, None));
                            idle_extra_capturers.len() - 1
                        }
                    };
                    let entry = &mut idle_extra_capturers[pos];
                    if entry.1.is_none() {
                        let init_extra = if mode == crate::config::CaptureMode::Mock {
                            let bounds = CaptureBounds::from_rect(
                                mon.left,
                                mon.top,
                                mon.left.saturating_add(mon.width as i32),
                                mon.top.saturating_add(mon.height as i32),
                            );
                            AutoCapturer::new_mock_with_options(
                                mon.width,
                                mon.height,
                                target.fps,
                                bounds,
                                mon.index,
                                mock_timeout_after_first,
                            )
                        } else {
                            AutoCapturer::new_for_monitor(
                                mon.width,
                                mon.height,
                                target.fps,
                                mode,
                                mon.index,
                            )
                        };
                        match init_extra {
                            Ok(c) => entry.1 = Some(c),
                            Err(err) => {
                                debug!(%err, monitor_index = mon.index, "live preview atlas extra capturer unavailable");
                            }
                        }
                    }
                    let mut extra_frame_out: Option<CapturedFrame> = None;
                    if let Some(ref mut ec) = entry.1 {
                        let warmup_attempts = if entry.2.is_none() { 4 } else { 1 };
                        for attempt in 0..warmup_attempts {
                            if attempt > 0 {
                                std::thread::sleep(Duration::from_millis(16));
                            }
                            match ec.capture_next() {
                                Ok(Some(f)) => {
                                    entry.2 = Some(f.clone());
                                    extra_frame_out = Some(f);
                                    break;
                                }
                                Ok(None) => {
                                    extra_frame_out = entry.2.clone();
                                }
                                Err(err) => {
                                    debug!(%err, monitor_index = mon.index, "live preview atlas extra capture error");
                                    entry.1 = None;
                                    extra_frame_out = entry.2.clone();
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(ef) = extra_frame_out {
                        collected.push((mon.index, ef));
                    }
                }
                if collected.len() >= 2 {
                    if !preview_mode.load(Ordering::Acquire)
                        || !preview_dual_atlas_req.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    atlas_partial_ticks = 0;
                    collected.sort_by_key(|(idx, _)| *idx);
                    let top = &collected[0].1;
                    let bottom = &collected[1].1;
                    let flipped_to_dual = !dual_atlas_active.swap(true, Ordering::AcqRel);
                    if flipped_to_dual {
                        last_atlas_hash = 0;
                        last_resend_at = None;
                        cap_tx.clear();
                        media_epoch.fetch_add(1, Ordering::AcqRel);
                        bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
                    }
                    drain_ipc_vcfg(&ipc_need_vcfg, &vcfg_req_gen, &sender_need_vcfg);
                    let cur_gen = session_gen.load(Ordering::Acquire);
                    let cur_epoch = media_epoch.load(Ordering::Acquire);
                    let cur_vcfg_gen = vcfg_req_gen.load(Ordering::Acquire);
                    let boundary_changed =
                        cur_gen != seen_gen || cur_epoch != seen_epoch || cur_vcfg_gen != seen_vcfg_gen;
                    let flush_pipe = idr_in_pipeline.swap(false, Ordering::AcqRel);
                    let wants_keyframe =
                        boundary_changed || flush_pipe || force_idr_flag.load(Ordering::Acquire);
                    let pair_hash = top
                        .frame_hash
                        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                        ^ bottom.frame_hash.rotate_left(17)
                        ^ ((top.width as u64) << 16)
                        ^ ((top.height as u64) << 28)
                        ^ ((bottom.width as u64) << 40)
                        ^ ((bottom.height as u64) << 52);
                    if watch_on
                        && (last_preview_sent_at.is_none_or(|t| t.elapsed() >= PREVIEW_INTERVAL)
                            || last_preview_state != HostScreenState::Active
                            || last_preview_locked)
                    {
                        if disp_mgr.current().privacy_screen {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::MetadataOnly {
                                screen_state: HostScreenState::PrivacyBlackout,
                                locked: false,
                                width: top.width,
                                height: top.height,
                            });
                            last_preview_state = HostScreenState::PrivacyBlackout;
                            last_preview_hash = pair_hash;
                            last_preview_locked = false;
                            last_preview_sent_at = Some(Instant::now());
                        } else if pair_hash != last_preview_hash
                            || last_preview_state != HostScreenState::Active
                            || last_preview_locked
                        {
                            let inputs: Vec<preview::MonitorPreviewInput> = collected
                                .iter()
                                .filter_map(|(idx, f)| {
                                    if f.bgra.is_empty() {
                                        return None;
                                    }
                                    let meta = preview_monitors.iter().find(|m| m.index == *idx)?;
                                    Some(preview::MonitorPreviewInput {
                                        monitor_index: meta.index,
                                        is_primary: meta.is_primary,
                                        orig_width: meta.width,
                                        orig_height: meta.height,
                                        frame: f.clone(),
                                    })
                                })
                                .collect();
                            if inputs.len() >= 2 {
                                let _ = preview_enc_tx.try_send(PreviewEncodeJob::MultiFrame {
                                    frames: inputs,
                                    screen_state: HostScreenState::Active,
                                    locked: false,
                                });
                                last_preview_state = HostScreenState::Active;
                                last_preview_hash = pair_hash;
                                last_preview_locked = false;
                                last_preview_sent_at = Some(Instant::now());
                            }
                        }
                    }
                    let content_changed = pair_hash != last_atlas_hash;
                    let cooldown_ok = boundary_changed
                        || flush_pipe
                        || last_resend_at.is_none_or(|t| {
                            t.elapsed()
                                >= Duration::from_millis(static_idr_resend_cooldown_ms(
                                    ewma_rtt.load(Ordering::Acquire),
                                ))
                        });
                    if content_changed || (wants_keyframe && cooldown_ok) {
                        let (atlas_layout, atlas_hash, frame_bgra) = if let Some(slot_idx) =
                            atlas_buf_pool
                                .iter()
                                .position(|b| Arc::strong_count(b) == 1)
                        {
                            let buf = Arc::get_mut(&mut atlas_buf_pool[slot_idx])
                                .expect("pool slot refcount == 1");
                            let (layout, hash) = preview_atlas::compose_dual_vertical_atlas_into(
                                top,
                                bottom,
                                buf,
                                &mut atlas_x_spans,
                            );
                            (layout, hash, Arc::clone(&atlas_buf_pool[slot_idx]))
                        } else if atlas_buf_pool.len() < MAX_ATLAS_BUF_POOL {
                            atlas_buf_pool.push(Arc::new(Vec::new()));
                            let slot_idx = atlas_buf_pool.len() - 1;
                            let buf = Arc::get_mut(&mut atlas_buf_pool[slot_idx])
                                .expect("new pool slot refcount == 1");
                            let (layout, hash) = preview_atlas::compose_dual_vertical_atlas_into(
                                top,
                                bottom,
                                buf,
                                &mut atlas_x_spans,
                            );
                            (layout, hash, Arc::clone(&atlas_buf_pool[slot_idx]))
                        } else {
                            let mut transient_buf = Vec::new();
                            let (layout, hash) = preview_atlas::compose_dual_vertical_atlas_into(
                                top,
                                bottom,
                                &mut transient_buf,
                                &mut atlas_x_spans,
                            );
                            (layout, hash, Arc::new(transient_buf))
                        };
                        resend_seq = resend_seq.saturating_add(1);
                        let atlas_frame = CapturedFrame {
                            seq: resend_seq,
                            timestamp_us: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_micros() as u64,
                            width: atlas_layout.atlas_w,
                            height: atlas_layout.atlas_h,
                            stride: (atlas_layout.atlas_w as usize) * 4,
                            bgra: frame_bgra,
                            #[cfg(windows)]
                            gpu_surface: None,
                            dirty: true,
                            frame_hash: atlas_hash,
                            is_dual_atlas: true,
                        };
                        last_atlas_hash = pair_hash;
                        seen_gen = cur_gen;
                        seen_epoch = cur_epoch;
                        seen_vcfg_gen = cur_vcfg_gen;
                        if !content_changed {
                            last_resend_at = Some(Instant::now());
                        } else {
                            last_resend_at = None;
                        }
                        if !preview_mode.load(Ordering::Acquire)
                            || !preview_dual_atlas_req.load(Ordering::Acquire)
                            || media_epoch.load(Ordering::Acquire) != cur_epoch
                        {
                            continue;
                        }
                        if cap_tx.push(atlas_frame).is_err() {
                            break;
                        }
                        next_deadline = Some(tick_start + frame_period);
                        sleeper.sleep_until(tick_start + frame_period);
                        continue;
                    }
                    sleeper.sleep_until(tick_start + frame_period);
                    continue;
                } else if atlas_partial_ticks < 20 {
                    atlas_partial_ticks += 1;
                    sleeper.sleep_until(Instant::now() + Duration::from_millis(40));
                    continue;
                }
                // Secondary monitor failed to warm up; fall back to single-monitor preview.
                if dual_atlas_active.swap(false, Ordering::AcqRel) {
                    atlas_buf_pool.clear();
                    last_atlas_hash = 0;
                    last_resend_at = None;
                    cap_tx.clear();
                    media_epoch.fetch_add(1, Ordering::AcqRel);
                    bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
                }
            } else {
                idle_extra_capturers.clear();
                if dual_atlas_active.swap(false, Ordering::AcqRel) {
                    atlas_buf_pool.clear();
                    last_atlas_hash = 0;
                    last_resend_at = None;
                    cap_tx.clear();
                    media_epoch.fetch_add(1, Ordering::AcqRel);
                    bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
                }
            }
        } else if in_preview_mode {
            idle_extra_capturers.clear();
            if dual_atlas_active.swap(false, Ordering::AcqRel) {
                last_atlas_hash = 0;
                last_resend_at = None;
                cap_tx.clear();
                media_epoch.fetch_add(1, Ordering::AcqRel);
                bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
            }
        }

        let mut captured_frame = false;
        if let Some(ref mut c) = capturer {
            if force_dxgi_recovery.swap(false, Ordering::AcqRel) {
                if c.request_dxgi_recovery() {
                    info!(
                        monitor_index = target.monitor_index,
                        "desktop unlocked: scheduling immediate WGC -> DXGI recovery probe"
                    );
                }
                last_resend_at = None;
            }
            let cur_static = static_capture.load(Ordering::Acquire);
            if cur_static != last_static {
                last_static = cur_static;
                c.set_static_mode(cur_static);
            }
            let preview_jpeg_due = watch_on
                && (last_preview_sent_at.is_none_or(|t| t.elapsed() >= PREVIEW_INTERVAL)
                    || last_preview_state != HostScreenState::Active
                    || last_preview_locked);
            let has_multi_interactive = preview_jpeg_due
                && get_cached_monitors(&mut cached_monitors, 2).len() >= 2;
            c.set_zero_copy_gpu(
                allow_zero_copy_gpu
                    && !(preview_jpeg_due && !has_multi_interactive)
                    && zero_copy_accepted.load(Ordering::Acquire),
            );
            match c.capture_next() {
                Ok(Some(frame)) => {
                    captured_frame = true;
                    let bounds = c.capture_bounds();
                    if bounds != last_bounds {
                        *capture_bounds.write().unwrap() = bounds;
                        last_bounds = bounds;
                        info!(?bounds, "capture bounds updated");
                    }
                    resend_seq = frame.seq;
                    last_frame = Some(frame.clone());
                    last_resend_at = None;
                    no_frame_since = None;
                    if preview_jpeg_due
                        && (frame.frame_hash != last_preview_hash
                            || last_preview_state != HostScreenState::Active
                            || last_preview_locked)
                    {
                        if disp_mgr.current().privacy_screen {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::MetadataOnly {
                                screen_state: HostScreenState::PrivacyBlackout,
                                locked: false,
                                width: frame.width,
                                height: frame.height,
                            });
                            last_preview_state = HostScreenState::PrivacyBlackout;
                            last_preview_hash = frame.frame_hash;
                            last_preview_locked = false;
                            last_preview_sent_at = Some(Instant::now());
                        } else if !frame.bgra.is_empty() && !has_multi_interactive {
                            let _ = preview_enc_tx.try_send(PreviewEncodeJob::Frame {
                                frame: frame.clone(),
                                screen_state: HostScreenState::Active,
                                locked: false,
                            });
                            last_preview_state = HostScreenState::Active;
                            last_preview_hash = frame.frame_hash;
                            last_preview_locked = false;
                            last_preview_sent_at = Some(Instant::now());
                        } else if has_multi_interactive {
                            last_preview_state = HostScreenState::Active;
                            last_preview_locked = false;
                            last_preview_sent_at = Some(Instant::now());
                        }
                    }
                    drain_ipc_vcfg(&ipc_need_vcfg, &vcfg_req_gen, &sender_need_vcfg);
                    seen_gen = session_gen.load(Ordering::Acquire);
                    seen_epoch = media_epoch.load(Ordering::Acquire);
                    seen_vcfg_gen = vcfg_req_gen.load(Ordering::Acquire);
                    if cap_tx.push(frame).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    // Static desktop (DXGI_ERROR_WAIT_TIMEOUT / unchanged WGC pool):
                    // Re-emit the last captured frame once per session/epoch/`vcfg_req_gen` change
                    // (avoiding sticky `need_vcfg` loops while a WAN write is awaiting).
                    drain_ipc_vcfg(&ipc_need_vcfg, &vcfg_req_gen, &sender_need_vcfg);
                    let cur_gen = session_gen.load(Ordering::Acquire);
                    let cur_epoch = media_epoch.load(Ordering::Acquire);
                    let cur_vcfg_gen = vcfg_req_gen.load(Ordering::Acquire);
                    let boundary_changed =
                        cur_gen != seen_gen || cur_epoch != seen_epoch || cur_vcfg_gen != seen_vcfg_gen;
                    let flush_pipe = if last_frame.is_some() {
                        idr_in_pipeline.swap(false, Ordering::AcqRel)
                    } else {
                        false
                    };
                    let wants_keyframe =
                        boundary_changed || flush_pipe || force_idr_flag.load(Ordering::Acquire);
                    if wants_keyframe {
                        let static_idr_cooldown = Duration::from_millis(
                            static_idr_resend_cooldown_ms(ewma_rtt.load(Ordering::Acquire)),
                        );
                        let cooldown_elapsed = boundary_changed
                            || flush_pipe
                            || last_resend_at
                                .is_none_or(|t| t.elapsed() >= static_idr_cooldown);
                        if cooldown_elapsed {
                            if let Some(ref cached) = last_frame {
                                resend_seq = resend_seq.saturating_add(1);
                                let mut replay = cached.clone();
                                replay.seq = resend_seq;
                                replay.timestamp_us = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_micros()
                                    as u64;
                                seen_gen = cur_gen;
                                seen_epoch = cur_epoch;
                                seen_vcfg_gen = cur_vcfg_gen;
                                if !flush_pipe {
                                    last_resend_at = Some(Instant::now());
                                }
                                if cap_tx.push(replay).is_err() {
                                    break;
                                }
                                if flush_pipe {
                                    continue;
                                }
                            } else if let Some(since) = no_frame_since {
                                if since.elapsed() >= INITIAL_FRAME_REINIT_TIMEOUT {
                                    debug!(
                                        monitor_index = target.monitor_index,
                                        "no initial capture frame within timeout; recreating capturer"
                                    );
                                    capturer = None;
                                    no_frame_since = Some(Instant::now());
                                    continue;
                                }
                            } else {
                                no_frame_since = Some(Instant::now());
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(%err, "capture_next error; reinitializing");
                    capturer = None;
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        }

        // Cumulative high-resolution deadline pacing prevents 15.625ms tick rounding & drift.
        // When `capture_next()` returned `Ok(None)` (e.g. DXGI already blocked waiting for a new
        // desktop present), reset `next_deadline` and sleep only the remaining budget (if any, as
        // on non-blocking WGC polls) so we catch the very next screen change immediately.
        let now = Instant::now();
        if captured_frame {
            let target_deadline = match next_deadline {
                Some(prev) if prev + frame_period > now => prev + frame_period,
                _ => tick_start + frame_period,
            };
            next_deadline = Some(target_deadline);
            sleeper.sleep_until(target_deadline);
        } else {
            next_deadline = None;
            let remaining_deadline = tick_start + frame_period;
            if remaining_deadline > now {
                sleeper.sleep_until(remaining_deadline);
            }
        }
    }
    drop(boost_guard);
}

fn materialize_cpu_frame_cached(last_frame: &mut Option<CapturedFrame>) -> Option<CapturedFrame> {
    let cur = last_frame.as_ref()?;
    if !cur.bgra.is_empty() {
        return Some(cur.clone());
    }
    #[cfg(windows)]
    {
        let buf = cur.ensure_cpu_bgra().ok()?;
        let mut out = cur.clone();
        out.stride = (out.width as usize) * 4;
        out.bgra = buf;
        out.gpu_surface = None;
        *last_frame = Some(out.clone());
        Some(out)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn run_encode_thread(
    _init_w: u16,
    _init_h: u16,
    init_fps: u8,
    init_bitrate_kbps: u32,
    preference: crate::config::EncoderPreference,
    cap_rx: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    enc_tx: Arc<BoundedDropOldestChannel<MediaPacket>>,
    connected: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
    media_epoch: Arc<AtomicU64>,
    mut reconf_rx: watch::Receiver<CaptureTarget>,
    ipc_need_vcfg: Arc<AtomicBool>,
    sender_need_vcfg: Arc<AtomicBool>,
    vcfg_req_gen: Arc<AtomicU64>,
    quality_reconf_gen: Arc<AtomicU64>,
    force_idr_flag: Arc<AtomicBool>,
    idr_in_pipeline: Arc<AtomicBool>,
    drop_p_until_idr: Arc<AtomicBool>,
    flow: Arc<Mutex<HostFlowBridge>>,
    is_lan_direct: Arc<AtomicBool>,
    user_display_override: Arc<AtomicBool>,
    target_bitrate_kbps: Arc<AtomicU32>,
    pacing_interval_us: Arc<AtomicU64>,
    preview_mode: Arc<AtomicBool>,
    preview_target_fps: Arc<AtomicU8>,
    _dual_atlas_active: Arc<AtomicBool>,
    zero_copy_accepted: Arc<AtomicBool>,
    desired_codec: Arc<AtomicU8>,
    encoded_frames: Arc<AtomicU64>,
    skipped_frames: Arc<AtomicU64>,
) {
    os_timing::elevate_encode_thread();
    let mut encoder: Option<MfH264Encoder> = None;
    let mut filter = StaticFrameFilter::new();
    let mut seen_gen = session_gen.load(Ordering::Acquire);
    let mut seen_epoch = media_epoch.load(Ordering::Acquire);
    let mut encoded_vcfg_gen = 0u64;
    let mut seen_quality_gen = quality_reconf_gen.load(Ordering::Acquire);
    let mut last_pushed_epoch = 0u64;
    let mut last_pushed_was_idr = false;
    let mut last_bitrate = init_bitrate_kbps;
    let mut hw_configured_bitrate = init_bitrate_kbps;
    let mut last_encoded_bitrate = init_bitrate_kbps;
    let mut last_auto_br_reconf_at: Option<Instant> = None;
    let mut last_static_refine_at: Option<Instant> = None;
    let init_reconf = *reconf_rx.borrow();
    let mut target_w = init_reconf.width;
    let mut target_h = init_reconf.height;
    let mut target_fps = init_fps.max(1);
    let mut scale_to_target = init_reconf.scale_to_target;
    let mut last_enc_params: Option<(u16, u16, u8, VideoCodec, bool)> = None;
    let mut last_capture_device: Option<(i64, usize)> = None;
    let mut next_encode_deadline: Option<Instant> = None;
    let mut last_pushed_extradata: Option<Vec<u8>> = None;

    loop {
        let frame = match cap_rx.pop_blocking_or_idle(|| {
            encoder.is_some() && !connected.load(Ordering::Acquire)
        }) {
            BlockingPop::Item(f) => f,
            BlockingPop::Idle => {
                encoder = None;
                last_enc_params = None;
                last_capture_device = None;
                last_pushed_extradata = None;
                next_encode_deadline = None;
                idr_in_pipeline.store(false, Ordering::Release);
                filter.reset();
                continue;
            }
            BlockingPop::Closed => break,
        };
        if reconf_rx.has_changed().unwrap_or(false) {
            let next = *reconf_rx.borrow_and_update();
            target_w = next.width;
            target_h = next.height;
            target_fps = next.fps.max(1);
            scale_to_target = next.scale_to_target;
        }

        if !connected.load(Ordering::Acquire) {
            encoder = None;
            last_enc_params = None;
            last_capture_device = None;
            last_pushed_extradata = None;
            next_encode_deadline = None;
            idr_in_pipeline.store(false, Ordering::Release);
            filter.reset();
            continue;
        }

        drain_ipc_vcfg(&ipc_need_vcfg, &vcfg_req_gen, &sender_need_vcfg);
        let cur_gen = session_gen.load(Ordering::Acquire);
        let mut cur_epoch = media_epoch.load(Ordering::Acquire);
        let target_codec = codec_from_u8(desired_codec.load(Ordering::Acquire));
        if cur_gen != seen_gen {
            seen_gen = cur_gen;
            seen_epoch = cur_epoch;
            filter.reset();
            next_encode_deadline = None;
            last_pushed_extradata = None;
            last_pushed_was_idr = false;
            bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
            let next = *reconf_rx.borrow_and_update();
            target_w = next.width;
            target_h = next.height;
            target_fps = next.fps.max(1);
            scale_to_target = next.scale_to_target;
        } else if cur_epoch != seen_epoch {
            seen_epoch = cur_epoch;
            filter.reset();
            next_encode_deadline = None;
            last_pushed_extradata = None;
            last_pushed_was_idr = false;
            let next = *reconf_rx.borrow_and_update();
            target_w = next.width;
            target_h = next.height;
            target_fps = next.fps.max(1);
            scale_to_target = next.scale_to_target;
        }

        let lan_direct = is_lan_direct.load(Ordering::Acquire);
        let manual_disp = user_display_override.load(Ordering::Acquire);
        let is_preview = preview_mode.load(Ordering::Acquire);
        let is_dual_atlas = is_preview && frame.is_dual_atlas;
        let (enc_w, enc_h, nominal_fps, pacing, paced_fps) = if is_preview {
            let p_fps = preview_target_fps.load(Ordering::Acquire).clamp(5, 24);
            let (pw, ph) = if is_dual_atlas {
                (frame.width, frame.height)
            } else {
                preview_atlas::compute_preview_stream_dims(
                    frame.width,
                    frame.height,
                    preview_atlas::PREVIEW_SINGLE_MAX_W,
                    preview_atlas::PREVIEW_SINGLE_MAX_H,
                )
            };
            let min_interval_us = (1_000_000u64 / p_fps as u64).max(40_000);
            let p_pacing = flow::PreEncodePacing {
                min_interval_ms: min_interval_us / 1_000,
                min_interval_us,
                should_pause: false,
            };
            (pw, ph, p_fps, p_pacing, p_fps)
        } else {
            // Smart WAN Relay profile + P2P WAN 60fps + explicit DisplayConfig target scaling (`WIN-06`).
            let (ew, eh, base_nominal_fps) = resolve_encode_dimensions(
                frame.width,
                frame.height,
                target_w,
                target_h,
                target_fps,
                lan_direct,
                manual_disp,
                scale_to_target,
            );
            let (nf, pc, pf) = {
                let f = flow.lock().unwrap();
                let fps = if f.has_user_ceiling_fps() || lan_direct {
                    base_nominal_fps.max(target_fps)
                } else if f.is_direct_link() && !manual_disp {
                    base_nominal_fps.max(target_fps.min(60))
                } else {
                    base_nominal_fps
                };
                (fps, f.pre_encode_pacing(fps, lan_direct), f.target_fps())
            };
            (ew, eh, nf, pc, pf)
        };
        pacing_interval_us.store(pacing.min_interval_us, Ordering::Release);

        let cur_vcfg_gen = vcfg_req_gen.load(Ordering::Acquire);
        let wants_vcfg_gen = cur_vcfg_gen != encoded_vcfg_gen;
        let cur_quality_gen = quality_reconf_gen.load(Ordering::Acquire);
        let quality_gen_changed = cur_quality_gen != seen_quality_gen;
        let explicit_idr = force_idr_flag.swap(false, Ordering::AcqRel);
        let mut force_idr = explicit_idr || wants_vcfg_gen;
        if encoder.is_none() {
            let br = target_bitrate_kbps.load(Ordering::Acquire);
            #[cfg(windows)]
            let init_res = {
                let shared_d3d11 = frame
                    .gpu_surface
                    .as_ref()
                    .map(|g| (g.device.clone(), g.adapter_luid));
                MfH264Encoder::new_with_src_size_codec_and_device(
                    frame.width,
                    frame.height,
                    enc_w,
                    enc_h,
                    nominal_fps,
                    br,
                    preference,
                    target_codec,
                    shared_d3d11,
                )
            };
            #[cfg(not(windows))]
            let init_res = MfH264Encoder::new_with_src_size_and_codec(
                frame.width,
                frame.height,
                enc_w,
                enc_h,
                nominal_fps,
                br,
                preference,
                target_codec,
            );
            match init_res {
                Ok(enc) => {
                    info!(
                        backend = enc.backend_name(),
                        codec = ?enc.codec(),
                        requested_codec = ?target_codec,
                        src_w = frame.width,
                        src_h = frame.height,
                        enc_w,
                        enc_h,
                        fps = enc.fps(),
                        nominal_fps,
                        requested_fps = target_fps,
                        lan_direct,
                        "MfH264Encoder initialized"
                    );
                    #[cfg(windows)]
                    if let Some(ref g) = frame.gpu_surface {
                        last_capture_device = Some((
                            g.adapter_luid,
                            windows::core::Interface::as_raw(&g.device) as usize,
                        ));
                        zero_copy_accepted.store(
                            enc.uses_shared_d3d11_device(&g.device),
                            Ordering::Release,
                        );
                    }
                    encoder = Some(enc);
                    last_bitrate = br;
                    hw_configured_bitrate = br;
                    last_encoded_bitrate = br;
                    last_enc_params = Some((enc_w, enc_h, nominal_fps, target_codec, is_dual_atlas));
                    force_idr = true;
                    sender_need_vcfg.store(true, Ordering::Release);
                }
                Err(err) => {
                    warn!(%err, "MfH264Encoder init failed");
                    if explicit_idr {
                        force_idr_flag.store(true, Ordering::Release);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        }

        let params_changed =
            last_enc_params != Some((enc_w, enc_h, nominal_fps, target_codec, is_dual_atlas));
        if params_changed {
            force_idr = true;
        }

        // Enforce encode-to-send dequeue gating (depth 2 on LAN Direct, depth 1 on WAN) for both
        // P-frames and duplicate same-epoch IDRs so a stalled WAN write can never spin the encoder
        // into an IDR eviction storm while LAN Wi-Fi bursts never stall 60–120fps delivery.
        let backpressure_depth = if lan_direct {
            PRE_ENCODE_BACKPRESSURE_DEPTH_LAN
        } else {
            PRE_ENCODE_BACKPRESSURE_DEPTH
        };
        let pace_interval = Duration::from_micros(
            pacing
                .min_interval_us
                .max(1_000_000u64 / nominal_fps.max(1) as u64),
        );
        let throttled = paced_fps < nominal_fps;
        let pipeline_flush = encoder
            .as_ref()
            .is_some_and(|e| e.has_idr_pending_in_pipeline());
        let queued_len = enc_tx.len();
        let same_epoch_saturated = cur_epoch == last_pushed_epoch
            && !params_changed
            && (queued_len >= ENCODED_TX_CHANNEL_CAP
                || (queued_len >= backpressure_depth && last_pushed_was_idr));
        let mut pending_next_deadline: Option<Instant> = None;
        if force_idr || pipeline_flush {
            if !encode_gate_should_allow(
                force_idr,
                pipeline_flush,
                same_epoch_saturated,
                pacing.should_pause,
                drop_p_until_idr.load(Ordering::Acquire),
                queued_len,
                backpressure_depth,
                false,
            ) {
                if explicit_idr && !wants_vcfg_gen {
                    force_idr_flag.store(true, Ordering::Release);
                }
                if pipeline_flush {
                    idr_in_pipeline.store(true, Ordering::Release);
                }
                continue;
            }
        } else {
            let (drop_now, next_dl) = should_pace_drop_and_advance(
                next_encode_deadline,
                Instant::now(),
                pace_interval,
                throttled,
            );
            if !encode_gate_should_allow(
                false,
                false,
                same_epoch_saturated,
                pacing.should_pause,
                drop_p_until_idr.load(Ordering::Acquire),
                queued_len,
                backpressure_depth,
                drop_now,
            ) {
                continue;
            }
            pending_next_deadline = Some(next_dl);
        }

        let cur_br_pre = target_bitrate_kbps.load(Ordering::Acquire);
        let static_refine_idr = !force_idr
            && cur_br_pre >= last_encoded_bitrate.saturating_mul(130) / 100
            && last_static_refine_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            && filter.check_encode(frame.frame_hash, enc_w, enc_h, false).is_none();
        if static_refine_idr {
            force_idr = true;
            last_static_refine_at = Some(Instant::now());
        }

        let Some(filter_decision) =
            filter.check_encode(frame.frame_hash, enc_w, enc_h, force_idr || pipeline_flush)
        else {
            filter.record_skipped();
            skipped_frames.store(filter.skipped_count(), Ordering::Release);
            continue;
        };

        let Some(ref mut enc) = encoder else {
            if explicit_idr {
                force_idr_flag.store(true, Ordering::Release);
            }
            continue;
        };

        let cur_br = target_bitrate_kbps.load(Ordering::Acquire);
        enc.set_pacing_fps(paced_fps);
        let requested_codec_changed =
            last_enc_params.is_some_and(|(_, _, _, prev_codec, _)| prev_codec != target_codec);
        let auto_br_drift = cur_br.abs_diff(hw_configured_bitrate);
        let auto_br_threshold = (hw_configured_bitrate.saturating_mul(40) / 100).max(300);
        let auto_br_reconf = !enc.supports_reliable_live_bitrate()
            && auto_br_drift >= auto_br_threshold
            && last_auto_br_reconf_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        let hw_bitrate_reconf = (quality_gen_changed || auto_br_reconf)
            && !enc.supports_reliable_live_bitrate()
            && cur_br != hw_configured_bitrate;
        if quality_gen_changed {
            seen_quality_gen = cur_quality_gen;
        }
        #[cfg(windows)]
        let luid_changed = frame.gpu_surface.as_ref().is_some_and(|g| {
            let cur = (
                g.adapter_luid,
                windows::core::Interface::as_raw(&g.device) as usize,
            );
            last_capture_device.is_some_and(|prev| prev != cur)
        });
        #[cfg(not(windows))]
        let luid_changed = false;
        if (params_changed
            && (enc.dimensions() != (enc_w, enc_h)
                || enc.fps() != nominal_fps
                || requested_codec_changed))
            || hw_bitrate_reconf
            || luid_changed
        {
            if hw_bitrate_reconf {
                last_auto_br_reconf_at = Some(Instant::now());
            }
            #[cfg(windows)]
            let reconf_res = {
                let shared_d3d11 = frame
                    .gpu_surface
                    .as_ref()
                    .map(|g| (g.device.clone(), g.adapter_luid));
                enc.reconfigure_with_src_codec_and_device(
                    frame.width,
                    frame.height,
                    enc_w,
                    enc_h,
                    nominal_fps,
                    cur_br,
                    target_codec,
                    shared_d3d11,
                )
            };
            #[cfg(not(windows))]
            let reconf_res = enc.reconfigure_with_src_and_codec(
                frame.width,
                frame.height,
                enc_w,
                enc_h,
                nominal_fps,
                cur_br,
                target_codec,
            );
            if let Err(err) = reconf_res {
                warn!(%err, "MfH264Encoder reconfigure failed; dropping encoder to recover");
                encoder = None;
                last_enc_params = None;
                last_capture_device = None;
                last_pushed_extradata = None;
                next_encode_deadline = None;
                idr_in_pipeline.store(false, Ordering::Release);
                filter.reset();
                drop_p_until_idr.store(true, Ordering::Release);
                sender_need_vcfg.store(true, Ordering::Release);
                force_idr_flag.store(true, Ordering::Release);
                continue;
            }
            info!(
                backend = enc.backend_name(),
                codec = ?enc.codec(),
                src_w = frame.width,
                src_h = frame.height,
                enc_w,
                enc_h,
                fps = enc.fps(),
                nominal_fps,
                bitrate_kbps = cur_br,
                hw_bitrate_reconf,
                lan_direct,
                "MfH264Encoder reconfigured"
            );
            #[cfg(windows)]
            if let Some(ref g) = frame.gpu_surface {
                last_capture_device = Some((
                    g.adapter_luid,
                    windows::core::Interface::as_raw(&g.device) as usize,
                ));
                zero_copy_accepted.store(
                    enc.uses_shared_d3d11_device(&g.device),
                    Ordering::Release,
                );
            }
            last_bitrate = cur_br;
            hw_configured_bitrate = cur_br;
            last_enc_params = Some((enc_w, enc_h, nominal_fps, target_codec, is_dual_atlas));
            flow.lock().unwrap().on_media_reconfigure();
            cur_epoch = media_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            seen_epoch = cur_epoch;
            sender_need_vcfg.store(true, Ordering::Release);
            force_idr = true;
        } else {
            last_enc_params = Some((enc_w, enc_h, nominal_fps, target_codec, is_dual_atlas));
            if cur_br != last_bitrate && enc.set_bitrate(cur_br).is_ok() {
                last_bitrate = cur_br;
            }
        }

        let mut enc_channel_closed = false;
        for _pass in 0..2 {
            let encode_started = Instant::now();
            match enc.encode_to_size(&frame, enc_w, enc_h, force_idr) {
                Ok(encoded) => {
                    #[cfg(windows)]
                    if let Some(ref g) = frame.gpu_surface {
                        zero_copy_accepted.store(
                            enc.uses_shared_d3d11_device(&g.device),
                            Ordering::Release,
                        );
                    }
                    let consumed_input = encoded.fed_input;
                    if consumed_input {
                        filter.commit_encoded(filter_decision);
                        last_encoded_bitrate = cur_br;
                        encoded_frames.store(filter.encoded_count(), Ordering::Release);
                        next_encode_deadline = if force_idr {
                            Some(encode_started + pace_interval)
                        } else {
                            pending_next_deadline
                        };
                    }
                    if !connected.load(Ordering::Acquire)
                        || session_gen.load(Ordering::Acquire) != cur_gen
                        || media_epoch.load(Ordering::Acquire) != cur_epoch
                    {
                        bump_vcfg_and_idr(&vcfg_req_gen, &sender_need_vcfg, &force_idr_flag);
                        break;
                    }

                    let in_pipe = enc.has_idr_pending_in_pipeline();
                    idr_in_pipeline.store(in_pipe, Ordering::Release);
                    if force_idr && !encoded.is_idr && !in_pipe {
                        force_idr_flag.store(true, Ordering::Release);
                    } else if encoded.is_idr {
                        encoded_vcfg_gen = cur_vcfg_gen;
                    }

                    let active_codec = enc.codec();
                    let vcfg = if let Some(ext) = encoded.sps_pps_extradata {
                        if last_pushed_extradata.as_ref() != Some(&ext) {
                            last_pushed_extradata = Some(ext.clone());
                            sender_need_vcfg.store(true, Ordering::Release);
                        }
                        Some(VideoConfig {
                            codec: active_codec,
                            width: enc_w,
                            height: enc_h,
                            fps: enc.fps(),
                            extradata: ext,
                            is_dual_atlas,
                        })
                    } else if (wants_vcfg_gen || encoded.is_idr) && !enc.extradata().is_empty() {
                        Some(VideoConfig {
                            codec: active_codec,
                            width: enc_w,
                            height: enc_h,
                            fps: enc.fps(),
                            extradata: enc.extradata().to_vec(),
                            is_dual_atlas,
                        })
                    } else {
                        None
                    };

                    let pushed_is_idr = encoded.is_idr;
                    let pushed_has_vcfg = vcfg.is_some();
                    let pkt = MediaPacket {
                        session_gen: cur_gen,
                        media_epoch: cur_epoch,
                        width: enc_w,
                        height: enc_h,
                        is_dual_atlas,
                        video_config: vcfg,
                        video_frame: VideoFrame {
                            is_idr: pushed_is_idr,
                            data: encoded.data,
                        },
                    };
                    match enc_tx.push_gop_safe(pkt, |p| {
                        p.video_frame.is_idr || p.video_config.is_some()
                    }) {
                        Ok(Some(evicted)) => {
                            last_pushed_epoch = cur_epoch;
                            last_pushed_was_idr = pushed_is_idr;
                            let same_epoch = evicted.session_gen == session_gen.load(Ordering::Acquire)
                                && evicted.media_epoch == media_epoch.load(Ordering::Acquire);
                            match gop_eviction_action(
                                same_epoch,
                                pushed_is_idr,
                                pushed_has_vcfg,
                                evicted.video_config.is_some(),
                            ) {
                                GopEvictionAction::None => {}
                                GopEvictionAction::DropPAndForceIdr => {
                                    drop_p_until_idr.store(true, Ordering::Release);
                                    force_idr_flag.store(true, Ordering::Release);
                                }
                                GopEvictionAction::BumpVcfgAndIdr => {
                                    drop_p_until_idr.store(true, Ordering::Release);
                                    bump_vcfg_and_idr(
                                        &vcfg_req_gen,
                                        &sender_need_vcfg,
                                        &force_idr_flag,
                                    );
                                }
                            }
                        }
                        Ok(None) => {
                            last_pushed_epoch = cur_epoch;
                            last_pushed_was_idr = pushed_is_idr;
                        }
                        Err(_) => {
                            enc_channel_closed = true;
                            break;
                        }
                    }
                    if consumed_input {
                        break;
                    }
                    // Async HW MFT drained a buffered frame without consuming `frame`; run one
                    // follow-up pass so the latest frame is actually fed into the encoder.
                }
                Err(err) => {
                    warn!(%err, "MfH264Encoder frame encode failed; dropping encoder to recover");
                    encoder = None;
                    last_enc_params = None;
                    last_capture_device = None;
                    last_pushed_extradata = None;
                    next_encode_deadline = None;
                    idr_in_pipeline.store(false, Ordering::Release);
                    filter.reset();
                    drop_p_until_idr.store(true, Ordering::Release);
                    sender_need_vcfg.store(true, Ordering::Release);
                    force_idr_flag.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if enc_channel_closed {
            break;
        }
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn cumulative_encode_pacing_handles_capture_jitter_without_dropping_at_60_and_120fps() {
        let t0 = Instant::now();
        for fps in [60u64, 120u64] {
            let interval = Duration::from_micros(1_000_000 / fps);
            let mut dl = None;
            let mut dropped = 0usize;
            // Alternate slow (half-interval + 1ms) and fast (1ms) capture arrivals on a fixed grid.
            for frame_idx in 0..20u64 {
                let grid = t0 + interval * (frame_idx as u32);
                let jitter = if frame_idx % 2 == 0 {
                    interval / 3
                } else {
                    Duration::from_millis(0)
                };
                let arrival = grid + jitter;
                let (drop_now, next_dl) = should_pace_drop_and_advance(dl, arrival, interval, false);
                if drop_now {
                    dropped += 1;
                } else {
                    dl = Some(next_dl);
                }
            }
            assert_eq!(dropped, 0, "expected 0 dropped frames under jitter at {fps}fps");
        }
    }

    #[test]
    fn throttled_pacing_limits_240hz_burst_to_30fps() {
        let t0 = Instant::now();
        let interval = Duration::from_micros(33_333);
        let mut dl = None;
        let mut kept = 0usize;
        for frame_idx in 0..240u32 {
            let arrival = t0 + Duration::from_micros(4_166) * frame_idx;
            let (drop_now, next_dl) = should_pace_drop_and_advance(dl, arrival, interval, true);
            if !drop_now {
                kept += 1;
                dl = Some(next_dl);
            }
        }
        assert!((29..=32).contains(&kept), "expected ~30fps kept from 240Hz burst, got {kept}");
    }

    #[test]
    fn resolve_encode_dimensions_defaults_wan_to_60fps() {
        assert_eq!(
            resolve_encode_dimensions(2560, 1600, 2560, 1600, 60, false, false, false),
            (1600, 1000, 60)
        );
        assert_eq!(
            resolve_encode_dimensions(2560, 1600, 2560, 1600, 120, false, false, false),
            (1600, 1000, 60)
        );
        assert_eq!(
            resolve_encode_dimensions(2560, 1600, 2560, 1600, 120, false, true, false),
            (2560, 1600, 120)
        );
        assert_eq!(
            resolve_encode_dimensions(2560, 1600, 2560, 1600, 120, true, false, false),
            (2560, 1600, 120)
        );
    }

    #[test]
    fn negotiated_max_and_effective_session_fps_follow_option_a_rules() {
        assert_eq!(compute_negotiated_max_fps(Some(240), 120, 60), 120);
        assert_eq!(compute_negotiated_max_fps(Some(60), 120, 60), 60);
        assert_eq!(compute_negotiated_max_fps(Some(144), 165, 60), 144);
        assert_eq!(compute_negotiated_max_fps(Some(240), 144, 60), 144);
        assert_eq!(compute_negotiated_max_fps(None, 120, 60), 60);
        assert_eq!(compute_negotiated_max_fps(Some(120), 0, 60), 60);

        // Auto: LAN defaults to negotiated Max; WAN defaults to 60fps capped to monitor Hz
        assert_eq!(
            resolve_effective_session_fps(HostFpsSelection::Auto, true, Some(240), 120, 60),
            120
        );
        assert_eq!(
            resolve_effective_session_fps(HostFpsSelection::Auto, false, Some(240), 120, 60),
            60
        );
        assert_eq!(
            resolve_effective_session_fps(HostFpsSelection::Auto, false, Some(50), 120, 60),
            50
        );
        // Max: always negotiated ceiling regardless of LAN/WAN
        assert_eq!(
            resolve_effective_session_fps(HostFpsSelection::Max, false, Some(240), 120, 60),
            120
        );
        // Fixed: clamped to active physical monitor Hz when known
        assert_eq!(
            resolve_effective_session_fps(HostFpsSelection::Fixed(120), true, Some(60), 120, 60),
            60
        );
        assert_eq!(
            resolve_effective_session_fps(HostFpsSelection::Fixed(120), false, None, 120, 60),
            120
        );
    }

    #[test]
    fn lock_screen_monitor_switch_guard_allows_only_primary() {
        assert!(!should_reject_monitor_switch_while_locked(true, 0, 0));
        assert!(should_reject_monitor_switch_while_locked(true, 1, 0));
        assert!(should_reject_monitor_switch_while_locked(true, 2, 0));
        assert!(!should_reject_monitor_switch_while_locked(false, 0, 0));
        assert!(!should_reject_monitor_switch_while_locked(false, 1, 0));
        assert!(!should_reject_monitor_switch_while_locked(true, 1, 1));
        assert!(should_reject_monitor_switch_while_locked(true, 0, 1));
    }

    #[test]
    fn polled_lock_state_guard_prevents_transition_bounce() {
        // Active guard holds locked=true while OS async transition finishes
        assert_eq!(resolve_polled_lock_state(false, 500, 1_200), (true, false));
        // Once OS reports locked=true, guard is cleared immediately
        assert_eq!(resolve_polled_lock_state(true, 600, 1_200), (true, true));
        // Expired guard releases back to unlocked and clears guard
        assert_eq!(resolve_polled_lock_state(false, 1_200, 1_200), (false, true));
        assert_eq!(resolve_polled_lock_state(false, 1_500, 1_200), (false, true));
        // No guard passes OS state straight through
        assert_eq!(resolve_polled_lock_state(false, 500, 0), (false, false));
        assert_eq!(resolve_polled_lock_state(true, 500, 0), (true, false));
    }

    #[test]
    fn wait_idle_timeout_sleeps_when_disconnected_and_no_preview() {
        let wake = CaptureWakeSignal::new();
        let connected = AtomicBool::new(false);
        let preview = AtomicBool::new(false);
        let shutdown = AtomicBool::new(false);
        let start = Instant::now();
        wake.wait_idle_timeout(Duration::from_millis(45), &connected, &preview, &shutdown);
        assert!(
            start.elapsed() >= Duration::from_millis(30),
            "wait_idle_timeout returned immediately instead of sleeping: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn gop_eviction_action_and_noise_udp_lan_classification() {
        // IDR cleanly evicting tail P-frame must NOT trigger drop_p_until_idr / second IDR.
        assert_eq!(gop_eviction_action(true, true, false, false), GopEvictionAction::None);
        assert_eq!(gop_eviction_action(true, true, true, true), GopEvictionAction::None);
        // Evicting a VideoConfig without carrying a replacement must re-bump vcfg + IDR.
        assert_eq!(
            gop_eviction_action(true, true, false, true),
            GopEvictionAction::BumpVcfgAndIdr
        );
        // Dropping an incoming P-frame must gate P-frames until next IDR.
        assert_eq!(
            gop_eviction_action(true, false, false, false),
            GopEvictionAction::DropPAndForceIdr
        );
        // Stale epoch evictions are ignored.
        assert_eq!(gop_eviction_action(false, false, false, true), GopEvictionAction::None);

        assert!(is_lan_direct_kind(TransportKind::NoiseUdpLanDirect));

        // Async MFT pipeline flush must bypass drop_p_until_idr, backpressure_depth, and pacing
        // so a trapped IDR never deadlocks on a static desktop.
        assert!(encode_gate_should_allow(false, true, false, false, true, 1, 1, true));
        assert!(!encode_gate_should_allow(false, true, true, false, false, 3, 1, false));
        // Regular P-frames remain gated by drop_p_until_idr and pacing.
        assert!(!encode_gate_should_allow(false, false, false, false, true, 0, 1, false));
        assert!(!encode_gate_should_allow(false, false, false, false, false, 0, 1, true));
    }
}
