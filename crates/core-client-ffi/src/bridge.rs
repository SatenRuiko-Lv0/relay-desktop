use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Instant;

use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;

use core_client::{SessionEvent, SessionStats};

use crate::error::FfiError;
use crate::types::{
    FfiAudioConfig, FfiAudioFrame, FfiCursorImage, FfiCursorState, FfiSessionState,
    FfiSessionStats, FfiVideoConfig, FfiVideoFrame,
};

const MAX_NON_IDR_VIDEO_QUEUE: usize = 64;
const MAX_AUDIO_QUEUE: usize = 128;

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

/// Returns the process-wide shared multi-threaded Tokio runtime for FFI sessions.
pub fn runtime() -> Result<&'static Runtime, FfiError> {
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .enable_all()
                .thread_name("rp-ffi-tokio")
                .build()
                .map_err(|e| format!("failed to create tokio runtime: {e}"))
        })
        .as_ref()
        .map_err(|reason| FfiError::Transport {
            reason: reason.clone(),
        })
}

/// Runs `fut` to completion on the shared Tokio runtime without panicking if invoked
/// from inside an existing Tokio runtime context.
pub fn block_on<F, T>(fut: F) -> Result<T, FfiError>
where
    F: Future<Output = T> + Send,
    T: Send,
{
    let rt = runtime()?;
    if tokio::runtime::Handle::try_current().is_ok() {
        thread::scope(|s| s.spawn(|| rt.block_on(fut)).join()).map_err(|_| FfiError::Transport {
            reason: "FFI runtime bridge thread panicked".into(),
        })
    } else {
        Ok(rt.block_on(fut))
    }
}

/// UniFFI callback interface implemented on Kotlin/Android to receive session events.
#[uniffi::export(callback_interface)]
pub trait SessionListener: Send + Sync {
    fn on_state_changed(&self, state: FfiSessionState);
    fn on_video_config(&self, config: FfiVideoConfig);
    fn on_video_frame(&self, frame: FfiVideoFrame);
    fn on_audio_config(&self, config: FfiAudioConfig);
    fn on_audio_frame(&self, frame: FfiAudioFrame);
    fn on_cursor_state(&self, state: FfiCursorState);
    fn on_cursor_image(&self, image: FfiCursorImage);
    fn on_clipboard(&self, seq_hash: u64, text: String);
    fn on_stats(&self, stats: FfiSessionStats);
    fn on_error(&self, error: FfiError);
}

#[derive(Debug)]
pub enum CallbackItem {
    StateChanged(FfiSessionState),
    VideoConfig(FfiVideoConfig),
    VideoFrame(FfiVideoFrame),
    AudioConfig(FfiAudioConfig),
    AudioFrame(FfiAudioFrame),
    CursorState(FfiCursorState),
    CursorImage(FfiCursorImage),
    Clipboard { seq_hash: u64, text: String },
    Stats(FfiSessionStats),
    Error(FfiError),
}

struct CallbackQueueInner {
    queue: VecDeque<CallbackItem>,
    non_idr_video_count: usize,
    audio_count: usize,
    closed: bool,
}

struct CallbackQueueState {
    mutex: Mutex<CallbackQueueInner>,
    cvar: Condvar,
}

/// Dedicated OS thread (`rp-ffi-cb`) dispatching `SessionListener` callbacks with bounded
/// priority backpressure: non-IDR video frames are bounded, older `Stats` and `CursorState`
/// updates are coalesced to latest-only, and older audio frames are shed before ever
/// dropping `StateChanged`, `VideoConfig`, `AudioConfig`, `CursorImage`, `Error`,
/// or IDR `VideoFrame`s.
pub struct CallbackDispatcher {
    state: Arc<CallbackQueueState>,
    thread_id: ThreadId,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl CallbackDispatcher {
    pub fn spawn(listener: Arc<dyn SessionListener>) -> Result<Self, FfiError> {
        let state = Arc::new(CallbackQueueState {
            mutex: Mutex::new(CallbackQueueInner {
                queue: VecDeque::with_capacity(64),
                non_idr_video_count: 0,
                audio_count: 0,
                closed: false,
            }),
            cvar: Condvar::new(),
        });

        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("rp-ffi-cb".into())
            .spawn(move || {
                run_callback_loop(thread_state, listener);
            })
            .map_err(|e| FfiError::Transport {
                reason: format!("failed to spawn callback dispatcher thread: {e}"),
            })?;

        let thread_id = handle.thread().id();
        Ok(Self {
            state,
            thread_id,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    pub fn push(&self, item: CallbackItem) {
        let mut inner = self.state.mutex.lock().unwrap();
        if inner.closed {
            return;
        }

        match &item {
            CallbackItem::VideoFrame(vf) if !vf.is_idr => {
                while inner.non_idr_video_count >= MAX_NON_IDR_VIDEO_QUEUE {
                    if let Some(pos) = inner
                        .queue
                        .iter()
                        .position(|ev| matches!(ev, CallbackItem::VideoFrame(f) if !f.is_idr))
                    {
                        inner.queue.remove(pos);
                        inner.non_idr_video_count = inner.non_idr_video_count.saturating_sub(1);
                    } else {
                        break;
                    }
                }
                inner.non_idr_video_count = inner.non_idr_video_count.saturating_add(1);
            }
            CallbackItem::AudioFrame(_) => {
                while inner.audio_count >= MAX_AUDIO_QUEUE {
                    if let Some(pos) = inner
                        .queue
                        .iter()
                        .position(|ev| matches!(ev, CallbackItem::AudioFrame(_)))
                    {
                        inner.queue.remove(pos);
                        inner.audio_count = inner.audio_count.saturating_sub(1);
                    } else {
                        break;
                    }
                }
                inner.audio_count = inner.audio_count.saturating_add(1);
            }
            CallbackItem::Stats(_) => {
                if let Some(pos) = inner
                    .queue
                    .iter()
                    .position(|ev| matches!(ev, CallbackItem::Stats(_)))
                {
                    inner.queue.remove(pos);
                }
            }
            CallbackItem::CursorState(_) => {
                if let Some(pos) = inner
                    .queue
                    .iter()
                    .position(|ev| matches!(ev, CallbackItem::CursorState(_)))
                {
                    inner.queue.remove(pos);
                }
            }
            _ => {}
        }

        inner.queue.push_back(item);
        self.state.cvar.notify_one();
    }
}

impl Drop for CallbackDispatcher {
    fn drop(&mut self) {
        {
            let mut inner = self.state.mutex.lock().unwrap();
            inner.closed = true;
            self.state.cvar.notify_all();
        }
        if thread::current().id() != self.thread_id {
            if let Some(handle) = self.join_handle.lock().unwrap().take() {
                let _ = handle.join();
            }
        }
    }
}

fn run_callback_loop(state: Arc<CallbackQueueState>, listener: Arc<dyn SessionListener>) {
    loop {
        let item = {
            let mut inner = state.mutex.lock().unwrap();
            loop {
                if let Some(ev) = inner.queue.pop_front() {
                    match &ev {
                        CallbackItem::VideoFrame(vf) if !vf.is_idr => {
                            inner.non_idr_video_count = inner.non_idr_video_count.saturating_sub(1);
                        }
                        CallbackItem::AudioFrame(_) => {
                            inner.audio_count = inner.audio_count.saturating_sub(1);
                        }
                        _ => {}
                    }
                    break Some(ev);
                }
                if inner.closed {
                    break None;
                }
                inner = state.cvar.wait(inner).unwrap();
            }
        };

        let Some(item) = item else {
            break;
        };

        match item {
            CallbackItem::StateChanged(s) => listener.on_state_changed(s),
            CallbackItem::VideoConfig(cfg) => listener.on_video_config(cfg),
            CallbackItem::VideoFrame(frame) => listener.on_video_frame(frame),
            CallbackItem::AudioConfig(cfg) => listener.on_audio_config(cfg),
            CallbackItem::AudioFrame(frame) => listener.on_audio_frame(frame),
            CallbackItem::CursorState(cs) => listener.on_cursor_state(cs),
            CallbackItem::CursorImage(img) => listener.on_cursor_image(img),
            CallbackItem::Clipboard { seq_hash, text } => listener.on_clipboard(seq_hash, text),
            CallbackItem::Stats(stats) => listener.on_stats(stats),
            CallbackItem::Error(err) => listener.on_error(err),
        }
    }
}

/// Computes `rx_bitrate_kbps` and `rx_fps` from cumulative `SessionStats`.
pub struct RateTracker {
    last_sample_at: Instant,
    last_rx_bytes: u64,
    last_rx_frames: u64,
    rx_bitrate_kbps: u32,
    rx_fps: f64,
}

impl Default for RateTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl RateTracker {
    pub fn new() -> Self {
        Self {
            last_sample_at: Instant::now(),
            last_rx_bytes: 0,
            last_rx_frames: 0,
            rx_bitrate_kbps: 0,
            rx_fps: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.last_sample_at = Instant::now();
        self.last_rx_bytes = 0;
        self.last_rx_frames = 0;
        self.rx_bitrate_kbps = 0;
        self.rx_fps = 0.0;
    }

    pub fn compute(&mut self, raw: &SessionStats) -> FfiSessionStats {
        let now = Instant::now();
        if raw.rx_bytes < self.last_rx_bytes || raw.rx_video_frames < self.last_rx_frames {
            self.last_sample_at = now;
            self.last_rx_bytes = raw.rx_bytes;
            self.last_rx_frames = raw.rx_video_frames;
            self.rx_bitrate_kbps = 0;
            self.rx_fps = 0.0;
        } else {
            let elapsed = now.duration_since(self.last_sample_at).as_secs_f64();
            if elapsed >= 0.25 {
                let delta_bytes = raw.rx_bytes - self.last_rx_bytes;
                let delta_frames = raw.rx_video_frames - self.last_rx_frames;
                let kbps = ((delta_bytes as f64) * 8.0 / 1000.0) / elapsed;
                self.rx_bitrate_kbps = kbps.round().clamp(0.0, u32::MAX as f64) as u32;
                self.rx_fps = (delta_frames as f64) / elapsed;
                self.last_rx_bytes = raw.rx_bytes;
                self.last_rx_frames = raw.rx_video_frames;
                self.last_sample_at = now;
            }
        }
        FfiSessionStats::from_raw(raw, self.rx_bitrate_kbps, self.rx_fps)
    }
}

/// Drains `core-client` `SessionEvent`s inside Tokio and feeds the dedicated OS callback dispatcher.
pub async fn forward_session_events(
    mut event_rx: mpsc::Receiver<SessionEvent>,
    dispatcher: Arc<CallbackDispatcher>,
    last_state: Arc<RwLock<FfiSessionState>>,
    rate_tracker: Arc<Mutex<RateTracker>>,
    lifecycle_gen: Arc<AtomicU64>,
    session_gen: u64,
) {
    while let Some(ev) = event_rx.recv().await {
        if lifecycle_gen.load(Ordering::SeqCst) != session_gen {
            break;
        }
        match ev {
            SessionEvent::StateChanged(s) => {
                let ffi_state: FfiSessionState = s.into();
                {
                    let mut guard = last_state.write().unwrap();
                    if lifecycle_gen.load(Ordering::SeqCst) != session_gen {
                        break;
                    }
                    *guard = ffi_state.clone();
                }
                dispatcher.push(CallbackItem::StateChanged(ffi_state));
            }
            SessionEvent::AuthRejected { code, reason } => {
                dispatcher.push(CallbackItem::Error(FfiError::AuthRejected {
                    code: code.into(),
                    reason,
                }));
            }
            SessionEvent::ProtocolViolation { channel, error } => {
                dispatcher.push(CallbackItem::Error(FfiError::Protocol {
                    reason: format!("{channel:?}: {error}"),
                }));
            }
            SessionEvent::VideoConfig(vc) => {
                dispatcher.push(CallbackItem::VideoConfig(vc.into()));
            }
            SessionEvent::VideoFrame {
                seq_id,
                timestamp_us,
                frame,
            } => {
                dispatcher.push(CallbackItem::VideoFrame(FfiVideoFrame {
                    seq_id,
                    timestamp_us,
                    is_idr: frame.is_idr,
                    data: frame.data,
                }));
            }
            SessionEvent::AudioConfig(ac) => {
                dispatcher.push(CallbackItem::AudioConfig(ac.into()));
            }
            SessionEvent::AudioFrame {
                seq_id,
                timestamp_us,
                frame,
            } => {
                dispatcher.push(CallbackItem::AudioFrame(FfiAudioFrame {
                    seq_id,
                    timestamp_us,
                    data: frame.data,
                }));
            }
            SessionEvent::CursorState(cs) => {
                dispatcher.push(CallbackItem::CursorState(cs.into()));
            }
            SessionEvent::CursorImage(ci) => {
                dispatcher.push(CallbackItem::CursorImage(ci.into()));
            }
            SessionEvent::Clipboard(cb) => {
                dispatcher.push(CallbackItem::Clipboard {
                    seq_hash: cb.seq_hash,
                    text: cb.text,
                });
            }
            SessionEvent::StatsUpdated(raw) => {
                let computed = rate_tracker.lock().unwrap().compute(&raw);
                dispatcher.push(CallbackItem::Stats(computed));
            }
            SessionEvent::Authenticated { .. }
            | SessionEvent::PeerAuthenticated { .. }
            | SessionEvent::DevicePaired(_)
            | SessionEvent::DeviceRevoked { .. }
            | SessionEvent::SessionReplaced { .. }
            | SessionEvent::Input(_)
            | SessionEvent::DisplayConfig(_)
            | SessionEvent::QualityConfig(_)
            | SessionEvent::MediaAck(_)
            | SessionEvent::IdrRequested { .. } => {}
        }
    }
}
