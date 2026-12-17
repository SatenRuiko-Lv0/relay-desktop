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
    FfiAudioConfig, FfiAudioFrame, FfiCursorImage, FfiCursorState, FfiHostLockState,
    FfiMonitorList, FfiSessionState, FfiSessionStats, FfiVideoConfig, FfiVideoFrame,
};

const MAX_NON_IDR_VIDEO_QUEUE: usize = 180;
const MAX_IDR_VIDEO_QUEUE: usize = 16;
const MAX_AUDIO_QUEUE: usize = 128;
/// Out-of-band sentinel timestamp paired with `is_idr = false` and empty payload to signal an
/// explicit GOP discontinuity across the locked UniFFI `on_video_frame` signature without ABI churn.
pub const VIDEO_DISCONTINUITY_SENTINEL_TS: u64 = u64::MAX;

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
    fn on_monitor_list(&self, list: FfiMonitorList);
    fn on_host_lock_state(&self, state: FfiHostLockState);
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
    MonitorList(FfiMonitorList),
    HostLockState(FfiHostLockState),
    Stats(FfiSessionStats),
    Error(FfiError),
}

struct QueuedCallback {
    session_gen: u64,
    item: CallbackItem,
}

struct CallbackQueueInner {
    queue: VecDeque<QueuedCallback>,
    non_idr_video_count: usize,
    idr_video_count: usize,
    audio_count: usize,
    min_session_gen: u64,
    awaiting_idr_after_drop: bool,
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
                idr_video_count: 0,
                audio_count: 0,
                min_session_gen: 0,
                awaiting_idr_after_drop: false,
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

    /// Purges all queued callbacks tagged with a previous session generation (`1..min_gen`)
    /// so stale frames/configs/states from a disconnected session never leak into a new session.
    ///
    /// Returns `true` if at least one queued `StateChanged` item was dropped during the purge,
    /// allowing the caller to avoid suppressing a replacement state transition when `last_state`
    /// already matched the dropped item.
    pub fn purge_before_gen(&self, min_gen: u64) -> bool {
        let mut inner = self.state.mutex.lock().unwrap();
        let advanced = min_gen > inner.min_session_gen;
        if !advanced {
            return false;
        }
        inner.min_session_gen = min_gen;
        let mut kept = VecDeque::with_capacity(inner.queue.len());
        let mut non_idr = 0usize;
        let mut idr = 0usize;
        let mut audio = 0usize;
        let mut purged_state_change = false;
        while let Some(entry) = inner.queue.pop_front() {
            if entry.session_gen != 0 && entry.session_gen < inner.min_session_gen {
                if matches!(entry.item, CallbackItem::StateChanged(_)) {
                    purged_state_change = true;
                }
                continue;
            }
            match &entry.item {
                CallbackItem::VideoFrame(vf) if vf.is_idr => idr += 1,
                CallbackItem::VideoFrame(_) => non_idr += 1,
                CallbackItem::AudioFrame(_) => audio += 1,
                _ => {}
            }
            kept.push_back(entry);
        }
        inner.queue = kept;
        inner.non_idr_video_count = non_idr;
        inner.idr_video_count = idr;
        inner.audio_count = audio;
        inner.awaiting_idr_after_drop = false;
        purged_state_change
    }

    /// Immediately closes the dispatcher, discards all pending queued callbacks, and wakes
    /// the dispatcher thread so teardown never delivers stale frames or hangs on drop.
    pub fn close_and_clear(&self) {
        let mut inner = self.state.mutex.lock().unwrap();
        inner.closed = true;
        inner.queue.clear();
        inner.non_idr_video_count = 0;
        inner.idr_video_count = 0;
        inner.audio_count = 0;
        inner.awaiting_idr_after_drop = false;
        self.state.cvar.notify_all();
    }

    /// Signals an explicit upstream video discontinuity (e.g. `event_tx` shed a non-IDR frame)
    /// without leaving orphaned trailing P-frames ahead of the decoder.
    pub fn push_video_discontinuity(&self, session_gen: u64, last_seq_id: u32) {
        let mut inner = self.state.mutex.lock().unwrap();
        if inner.closed || (session_gen != 0 && session_gen < inner.min_session_gen) {
            return;
        }
        Self::flush_orphaned_non_idr_locked(&mut inner);
        inner.awaiting_idr_after_drop = true;
        Self::replace_or_push_discontinuity_locked(&mut inner, session_gen, last_seq_id);
        self.state.cvar.notify_one();
    }

    fn is_discontinuity_sentinel(item: &CallbackItem) -> bool {
        matches!(
            item,
            CallbackItem::VideoFrame(f)
                if !f.is_idr && f.data.is_empty() && f.timestamp_us == VIDEO_DISCONTINUITY_SENTINEL_TS
        )
    }

    fn flush_orphaned_non_idr_locked(inner: &mut CallbackQueueInner) {
        let mut kept = VecDeque::with_capacity(inner.queue.len());
        let mut non_idr = 0usize;
        let mut idr = 0usize;
        while let Some(entry) = inner.queue.pop_front() {
            match &entry.item {
                CallbackItem::VideoFrame(f) if !f.is_idr => continue,
                CallbackItem::VideoFrame(_) => {
                    idr += 1;
                    kept.push_back(entry);
                }
                _ => kept.push_back(entry),
            }
        }
        inner.queue = kept;
        inner.non_idr_video_count = non_idr;
        inner.idr_video_count = idr;
        let _ = &mut non_idr;
    }

    fn replace_or_push_discontinuity_locked(
        inner: &mut CallbackQueueInner,
        session_gen: u64,
        last_seq_id: u32,
    ) {
        if let Some(pos) = inner
            .queue
            .iter()
            .position(|ev| Self::is_discontinuity_sentinel(&ev.item))
        {
            inner.queue.remove(pos);
            inner.non_idr_video_count = inner.non_idr_video_count.saturating_sub(1);
        }
        inner.non_idr_video_count = inner.non_idr_video_count.saturating_add(1);
        inner.queue.push_back(QueuedCallback {
            session_gen,
            item: CallbackItem::VideoFrame(FfiVideoFrame {
                seq_id: last_seq_id,
                timestamp_us: VIDEO_DISCONTINUITY_SENTINEL_TS,
                is_idr: false,
                data: Vec::new(),
            }),
        });
    }

    fn drop_video_before_index_locked(inner: &mut CallbackQueueInner, cutoff_idx: usize) {
        let mut kept = VecDeque::with_capacity(inner.queue.len());
        let mut non_idr = 0usize;
        let mut idr = 0usize;
        for (idx, entry) in inner.queue.drain(..).enumerate() {
            let is_video = matches!(entry.item, CallbackItem::VideoFrame(_));
            if idx < cutoff_idx && is_video {
                continue;
            }
            match &entry.item {
                CallbackItem::VideoFrame(f) if f.is_idr => idr += 1,
                CallbackItem::VideoFrame(_) => non_idr += 1,
                _ => {}
            }
            kept.push_back(entry);
        }
        inner.queue = kept;
        inner.non_idr_video_count = non_idr;
        inner.idr_video_count = idr;
    }

    pub fn push(&self, item: CallbackItem) {
        self.push_for_gen(0, item);
    }

    pub fn push_for_gen(&self, session_gen: u64, item: CallbackItem) {
        let mut inner = self.state.mutex.lock().unwrap();
        if inner.closed {
            return;
        }
        if session_gen != 0 && session_gen < inner.min_session_gen {
            return;
        }

        match &item {
            CallbackItem::VideoFrame(vf) if !vf.is_idr => {
                if inner.awaiting_idr_after_drop {
                    Self::replace_or_push_discontinuity_locked(&mut inner, session_gen, vf.seq_id);
                    self.state.cvar.notify_one();
                    return;
                }
                if inner.non_idr_video_count >= MAX_NON_IDR_VIDEO_QUEUE {
                    // Preserve an unbroken GOP by jumping to the newest queued IDR when available;
                    // otherwise flush non-IDR frames atomically and emit one discontinuity sentinel.
                    if let Some(newest_idr_pos) = inner
                        .queue
                        .iter()
                        .rposition(|ev| matches!(&ev.item, CallbackItem::VideoFrame(f) if f.is_idr))
                    {
                        Self::drop_video_before_index_locked(&mut inner, newest_idr_pos);
                    }
                    if inner.non_idr_video_count >= MAX_NON_IDR_VIDEO_QUEUE {
                        Self::flush_orphaned_non_idr_locked(&mut inner);
                        inner.awaiting_idr_after_drop = true;
                        Self::replace_or_push_discontinuity_locked(
                            &mut inner,
                            session_gen,
                            vf.seq_id,
                        );
                        self.state.cvar.notify_one();
                        return;
                    }
                }
                inner.non_idr_video_count = inner.non_idr_video_count.saturating_add(1);
            }
            CallbackItem::VideoFrame(_) => {
                inner.awaiting_idr_after_drop = false;
                while inner.idr_video_count >= MAX_IDR_VIDEO_QUEUE {
                    // Drop the oldest IDR together with any orphaned P-frames trailing behind it
                    // up to the second-oldest IDR so MediaCodec never receives headless P-frames.
                    let mut idr_positions = inner
                        .queue
                        .iter()
                        .enumerate()
                        .filter_map(|(i, ev)| {
                            matches!(&ev.item, CallbackItem::VideoFrame(f) if f.is_idr).then_some(i)
                        });
                    let _oldest = idr_positions.next();
                    if let Some(second_idr) = idr_positions.next() {
                        Self::drop_video_before_index_locked(&mut inner, second_idr);
                    } else {
                        Self::flush_orphaned_non_idr_locked(&mut inner);
                        break;
                    }
                }
                inner.idr_video_count = inner.idr_video_count.saturating_add(1);
            }
            CallbackItem::AudioFrame(_) => {
                while inner.audio_count >= MAX_AUDIO_QUEUE {
                    if let Some(pos) = inner
                        .queue
                        .iter()
                        .position(|ev| matches!(&ev.item, CallbackItem::AudioFrame(_)))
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
                    .position(|ev| matches!(&ev.item, CallbackItem::Stats(_)))
                {
                    inner.queue.remove(pos);
                }
            }
            CallbackItem::MonitorList(_) => {
                if let Some(pos) = inner
                    .queue
                    .iter()
                    .position(|ev| matches!(&ev.item, CallbackItem::MonitorList(_)))
                {
                    inner.queue.remove(pos);
                }
            }
            CallbackItem::CursorState(_) => {
                if let Some(pos) = inner
                    .queue
                    .iter()
                    .position(|ev| matches!(&ev.item, CallbackItem::CursorState(_)))
                {
                    inner.queue.remove(pos);
                }
            }
            _ => {}
        }

        inner.queue.push_back(QueuedCallback { session_gen, item });
        self.state.cvar.notify_one();
    }
}

impl Drop for CallbackDispatcher {
    fn drop(&mut self) {
        self.close_and_clear();
        // Never self-join `rp-ffi-cb` or block a Tokio worker thread on a slow JNI callback.
        if thread::current().id() != self.thread_id
            && tokio::runtime::Handle::try_current().is_err()
        {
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
                if inner.closed {
                    break None;
                }
                if let Some(entry) = inner.queue.pop_front() {
                    match &entry.item {
                        CallbackItem::VideoFrame(vf) if !vf.is_idr => {
                            inner.non_idr_video_count = inner.non_idr_video_count.saturating_sub(1);
                        }
                        CallbackItem::VideoFrame(_) => {
                            inner.idr_video_count = inner.idr_video_count.saturating_sub(1);
                        }
                        CallbackItem::AudioFrame(_) => {
                            inner.audio_count = inner.audio_count.saturating_sub(1);
                        }
                        _ => {}
                    }
                    if entry.session_gen != 0 && entry.session_gen < inner.min_session_gen {
                        continue;
                    }
                    break Some(entry.item);
                }
                inner = state.cvar.wait(inner).unwrap();
            }
        };

        let Some(item) = item else {
            break;
        };

        let dispatch_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match item {
            CallbackItem::StateChanged(s) => listener.on_state_changed(s),
            CallbackItem::VideoConfig(cfg) => listener.on_video_config(cfg),
            CallbackItem::VideoFrame(frame) => listener.on_video_frame(frame),
            CallbackItem::AudioConfig(cfg) => listener.on_audio_config(cfg),
            CallbackItem::AudioFrame(frame) => listener.on_audio_frame(frame),
            CallbackItem::CursorState(cs) => listener.on_cursor_state(cs),
            CallbackItem::CursorImage(img) => listener.on_cursor_image(img),
            CallbackItem::Clipboard { seq_hash, text } => listener.on_clipboard(seq_hash, text),
            CallbackItem::MonitorList(list) => listener.on_monitor_list(list),
            CallbackItem::HostLockState(lock) => listener.on_host_lock_state(lock),
            CallbackItem::Stats(stats) => listener.on_stats(stats),
            CallbackItem::Error(err) => listener.on_error(err),
        }));
        if dispatch_res.is_err() {
            tracing::warn!(
                "SessionListener callback panicked on rp-ffi-cb; caught to keep callback thread alive"
            );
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
#[allow(clippy::too_many_arguments)]
pub async fn forward_session_events(
    mut event_rx: mpsc::Receiver<SessionEvent>,
    dispatcher: Arc<CallbackDispatcher>,
    last_state: Arc<RwLock<FfiSessionState>>,
    last_monitors: Arc<RwLock<FfiMonitorList>>,
    last_lock_state: Arc<RwLock<FfiHostLockState>>,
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
                let mut guard = last_state.write().unwrap();
                if lifecycle_gen.load(Ordering::SeqCst) != session_gen {
                    break;
                }
                *guard = ffi_state.clone();
                dispatcher.push_for_gen(session_gen, CallbackItem::StateChanged(ffi_state));
            }
            SessionEvent::AuthRejected { code, reason } => {
                dispatcher.push_for_gen(
                    session_gen,
                    CallbackItem::Error(FfiError::AuthRejected {
                        code: code.into(),
                        reason,
                    }),
                );
            }
            SessionEvent::ProtocolViolation { channel, error } => {
                dispatcher.push_for_gen(
                    session_gen,
                    CallbackItem::Error(FfiError::Protocol {
                        reason: format!("{channel:?}: {error}"),
                    }),
                );
            }
            SessionEvent::VideoConfig(vc) => {
                dispatcher.push_for_gen(session_gen, CallbackItem::VideoConfig(vc.into()));
            }
            SessionEvent::VideoFrame {
                seq_id,
                timestamp_us,
                frame,
            } => {
                dispatcher.push_for_gen(
                    session_gen,
                    CallbackItem::VideoFrame(FfiVideoFrame {
                        seq_id,
                        timestamp_us,
                        is_idr: frame.is_idr,
                        data: frame.data,
                    }),
                );
            }
            SessionEvent::VideoDiscontinuity { last_seq_id } => {
                dispatcher.push_video_discontinuity(session_gen, last_seq_id);
            }
            SessionEvent::AudioConfig(ac) => {
                dispatcher.push_for_gen(session_gen, CallbackItem::AudioConfig(ac.into()));
            }
            SessionEvent::AudioFrame {
                seq_id,
                timestamp_us,
                frame,
            } => {
                dispatcher.push_for_gen(
                    session_gen,
                    CallbackItem::AudioFrame(FfiAudioFrame {
                        seq_id,
                        timestamp_us,
                        data: frame.data,
                    }),
                );
            }
            SessionEvent::CursorState(cs) => {
                dispatcher.push_for_gen(session_gen, CallbackItem::CursorState(cs.into()));
            }
            SessionEvent::CursorImage(ci) => {
                dispatcher.push_for_gen(session_gen, CallbackItem::CursorImage(ci.into()));
            }
            SessionEvent::Clipboard(cb) => {
                dispatcher.push_for_gen(
                    session_gen,
                    CallbackItem::Clipboard {
                        seq_hash: cb.seq_hash,
                        text: cb.text,
                    },
                );
            }
            SessionEvent::MonitorList(ml) => {
                let ffi_list: FfiMonitorList = ml.into();
                let mut guard = last_monitors.write().unwrap();
                if lifecycle_gen.load(Ordering::SeqCst) != session_gen {
                    break;
                }
                *guard = ffi_list.clone();
                dispatcher.push_for_gen(session_gen, CallbackItem::MonitorList(ffi_list));
            }
            SessionEvent::HostLockState(ls) => {
                let ffi_lock: FfiHostLockState = ls.into();
                let mut guard = last_lock_state.write().unwrap();
                if lifecycle_gen.load(Ordering::SeqCst) != session_gen {
                    break;
                }
                *guard = ffi_lock.clone();
                dispatcher.push_for_gen(session_gen, CallbackItem::HostLockState(ffi_lock));
            }
            SessionEvent::StatsUpdated(raw) => {
                let computed = {
                    let mut guard = rate_tracker.lock().unwrap();
                    if lifecycle_gen.load(Ordering::SeqCst) != session_gen {
                        break;
                    }
                    guard.compute(&raw)
                };
                dispatcher.push_for_gen(session_gen, CallbackItem::Stats(computed));
            }
            SessionEvent::Authenticated { .. }
            | SessionEvent::PeerAuthenticated { .. }
            | SessionEvent::DevicePaired(_)
            | SessionEvent::DeviceRevoked { .. }
            | SessionEvent::SessionReplaced { .. }
            | SessionEvent::Input(_)
            | SessionEvent::DisplayConfig(_)
            | SessionEvent::QualityConfig(_)
            | SessionEvent::SwitchMonitor(_)
            | SessionEvent::MonitorsRequested
            | SessionEvent::SystemAction(_)
            | SessionEvent::MediaAck(_)
            | SessionEvent::IdrRequested { .. } => {}
        }
    }
}
