use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Instant;

use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;

use core_client::{SessionEvent, SessionStats};

use crate::error::FfiError;
use crate::types::{
    FfiAudioConfig, FfiAudioFrame, FfiCursorImage, FfiCursorState, FfiHostLockState,
    FfiHostPreview, FfiMonitorList, FfiOnlineHost, FfiSessionState, FfiSessionStats,
    FfiVideoConfig, FfiVideoFrame,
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
            let mut builder = Builder::new_multi_thread();
            builder.enable_all().thread_name("rp-ffi-tokio");
            #[cfg(target_os = "android")]
            {
                builder
                    .worker_threads(2)
                    .max_blocking_threads(16)
                    .thread_keep_alive(std::time::Duration::from_secs(5));
            }
            builder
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

/// UniFFI callback interface for real-time `/v1/directory` host list and encrypted preview updates.
#[uniffi::export(callback_interface)]
pub trait DirectoryWatcherListener: Send + Sync {
    fn on_online_hosts(&self, hosts: Vec<FfiOnlineHost>);
    fn on_host_preview(&self, preview: FfiHostPreview);
}

struct DirCallbackInner {
    latest_hosts: Option<Vec<FfiOnlineHost>>,
    previews: VecDeque<FfiHostPreview>,
    closed: bool,
}

struct DirCallbackState {
    mutex: Mutex<DirCallbackInner>,
    cvar: Condvar,
}

/// Dedicated OS thread (`rp-ffi-dir-cb`) executing `DirectoryWatcherListener` callbacks off
/// Tokio worker threads so JNI/bitmap work never stalls network I/O.
pub struct DirectoryCallbackDispatcher {
    state: Arc<DirCallbackState>,
    thread_id: ThreadId,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl DirectoryCallbackDispatcher {
    pub fn spawn(listener: Arc<dyn DirectoryWatcherListener>) -> Result<Self, FfiError> {
        let state = Arc::new(DirCallbackState {
            mutex: Mutex::new(DirCallbackInner {
                latest_hosts: None,
                previews: VecDeque::with_capacity(8),
                closed: false,
            }),
            cvar: Condvar::new(),
        });
        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("rp-ffi-dir-cb".into())
            .spawn(move || loop {
                enum DirItem {
                    Hosts(Vec<FfiOnlineHost>),
                    Preview(FfiHostPreview),
                }
                let next = {
                    let mut inner = thread_state.mutex.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if inner.closed {
                            break None;
                        }
                        if let Some(hosts) = inner.latest_hosts.take() {
                            break Some(DirItem::Hosts(hosts));
                        }
                        if let Some(prev) = inner.previews.pop_front() {
                            break Some(DirItem::Preview(prev));
                        }
                        inner = thread_state
                            .cvar
                            .wait(inner)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                };
                let Some(item) = next else { break };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match item {
                    DirItem::Hosts(hosts) => listener.on_online_hosts(hosts),
                    DirItem::Preview(prev) => listener.on_host_preview(prev),
                }));
            })
            .map_err(|e| FfiError::Transport {
                reason: format!("failed to spawn directory callback thread: {e}"),
            })?;
        let thread_id = handle.thread().id();
        Ok(Self {
            state,
            thread_id,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    pub fn push_hosts(&self, hosts: Vec<FfiOnlineHost>) {
        let mut inner = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        inner.latest_hosts = Some(hosts);
        self.state.cvar.notify_one();
    }

    pub fn push_preview(&self, preview: FfiHostPreview) {
        let mut inner = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        // Coalesce pending preview frames per room so slow UI decoding stays fresh.
        if let Some(existing) = inner
            .previews
            .iter_mut()
            .find(|p| p.room_id == preview.room_id)
        {
            *existing = preview;
        } else {
            if inner.previews.len() >= 16 {
                inner.previews.pop_front();
            }
            inner.previews.push_back(preview);
        }
        self.state.cvar.notify_one();
    }

    pub fn close_and_clear(&self) {
        let mut inner = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.latest_hosts = None;
        inner.previews.clear();
        self.state.cvar.notify_all();
    }
}

impl Drop for DirectoryCallbackDispatcher {
    fn drop(&mut self) {
        self.close_and_clear();
        if thread::current().id() != self.thread_id
            && tokio::runtime::Handle::try_current().is_err()
        {
            if let Some(handle) = self
                .join_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = handle.join();
            }
        }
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
    DirectPullBarrier(crate::direct_pull::DirectPullBarrierGuard),
}

struct QueuedCallback {
    session_gen: u64,
    item: CallbackItem,
}

struct CallbackQueueInner {
    queue: VecDeque<QueuedCallback>,
    latest_cursor_state: Option<(u64, FfiCursorState)>,
    latest_monitor_list: Option<(u64, FfiMonitorList)>,
    latest_stats: Option<(u64, FfiSessionStats)>,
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
                latest_cursor_state: None,
                latest_monitor_list: None,
                latest_stats: None,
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
        if inner
            .latest_cursor_state
            .as_ref()
            .is_some_and(|(g, _)| *g != 0 && *g < inner.min_session_gen)
        {
            inner.latest_cursor_state = None;
        }
        if inner
            .latest_monitor_list
            .as_ref()
            .is_some_and(|(g, _)| *g != 0 && *g < inner.min_session_gen)
        {
            inner.latest_monitor_list = None;
        }
        if inner
            .latest_stats
            .as_ref()
            .is_some_and(|(g, _)| *g != 0 && *g < inner.min_session_gen)
        {
            inner.latest_stats = None;
        }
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
        inner.latest_cursor_state = None;
        inner.latest_monitor_list = None;
        inner.latest_stats = None;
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
        inner.non_idr_video_count = 0;
        inner.idr_video_count = idr;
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

        match item {
            CallbackItem::CursorState(cs) => {
                inner.latest_cursor_state = Some((session_gen, cs));
                self.state.cvar.notify_one();
                return;
            }
            CallbackItem::MonitorList(list) => {
                inner.latest_monitor_list = Some((session_gen, list));
                self.state.cvar.notify_one();
                return;
            }
            CallbackItem::Stats(stats) => {
                inner.latest_stats = Some((session_gen, stats));
                self.state.cvar.notify_one();
                return;
            }
            CallbackItem::VideoFrame(ref vf) if !vf.is_idr => {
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
                inner.queue.push_back(QueuedCallback { session_gen, item });
                self.state.cvar.notify_one();
                return;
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
                if let Some((session_gen, list)) = inner.latest_monitor_list.take() {
                    if session_gen != 0 && session_gen < inner.min_session_gen {
                        continue;
                    }
                    break Some(CallbackItem::MonitorList(list));
                }
                if let Some((session_gen, cs)) = inner.latest_cursor_state.take() {
                    if session_gen != 0 && session_gen < inner.min_session_gen {
                        continue;
                    }
                    break Some(CallbackItem::CursorState(cs));
                }
                if let Some((session_gen, stats)) = inner.latest_stats.take() {
                    if session_gen != 0 && session_gen < inner.min_session_gen {
                        continue;
                    }
                    break Some(CallbackItem::Stats(stats));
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
            CallbackItem::DirectPullBarrier(guard) => drop(guard),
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
    last_video_dual_atlas: Arc<AtomicBool>,
    direct_video_pull_enabled: Arc<AtomicBool>,
    direct_video_queue: Arc<crate::direct_pull::DirectVideoQueue>,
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
                if direct_video_pull_enabled.load(Ordering::Acquire) {
                    if let Some(guard) = direct_video_queue.allocate_barrier(session_gen) {
                        dispatcher.push_for_gen(session_gen, CallbackItem::DirectPullBarrier(guard));
                    }
                }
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
                last_video_dual_atlas.store(vc.is_dual_atlas, Ordering::Release);
                dispatcher.push_for_gen(session_gen, CallbackItem::VideoConfig(vc.into()));
                if direct_video_pull_enabled.load(Ordering::Acquire) {
                    if let Some(guard) = direct_video_queue.allocate_barrier(session_gen) {
                        dispatcher.push_for_gen(session_gen, CallbackItem::DirectPullBarrier(guard));
                    }
                }
            }
            SessionEvent::VideoFrame {
                seq_id,
                timestamp_us,
                frame,
            } => {
                if direct_video_pull_enabled.load(Ordering::Acquire) {
                    direct_video_queue.push_frame(
                        session_gen,
                        seq_id,
                        timestamp_us,
                        frame.is_idr,
                        frame.data,
                    );
                } else {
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
            }
            SessionEvent::VideoDiscontinuity { last_seq_id } => {
                if direct_video_pull_enabled.load(Ordering::Acquire) {
                    direct_video_queue.push_discontinuity(session_gen, last_seq_id);
                } else {
                    dispatcher.push_video_discontinuity(session_gen, last_seq_id);
                }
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
            | SessionEvent::IdrRequested { .. }
            | SessionEvent::SessionModeChanged(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FfiDirectPathKind, FfiMonitorInfo, FfiTransportKind, FfiVideoCodec};
    use std::sync::atomic::AtomicUsize;

    struct CoalesceProbeListener {
        cursors: Mutex<Vec<FfiCursorState>>,
        monitors: Mutex<Vec<FfiMonitorList>>,
        stats: Mutex<Vec<FfiSessionStats>>,
        states: Mutex<Vec<FfiSessionState>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        done_count: AtomicUsize,
        done_cvar: Arc<(Mutex<usize>, Condvar)>,
    }

    impl SessionListener for CoalesceProbeListener {
        fn on_state_changed(&self, state: FfiSessionState) {
            self.states.lock().unwrap().push(state);
            let mut g = self.done_cvar.0.lock().unwrap();
            *g += 1;
            self.done_cvar.1.notify_all();
        }
        fn on_video_config(&self, _config: FfiVideoConfig) {
            let (m, cv) = &*self.gate;
            let mut opened = m.lock().unwrap();
            while !*opened {
                opened = cv.wait(opened).unwrap();
            }
        }
        fn on_video_frame(&self, _frame: FfiVideoFrame) {}
        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, state: FfiCursorState) {
            self.cursors.lock().unwrap().push(state);
            self.done_count.fetch_add(1, Ordering::Relaxed);
        }
        fn on_cursor_image(&self, _image: FfiCursorImage) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, list: FfiMonitorList) {
            self.monitors.lock().unwrap().push(list);
        }
        fn on_host_lock_state(&self, _state: FfiHostLockState) {}
        fn on_stats(&self, stats: FfiSessionStats) {
            self.stats.lock().unwrap().push(stats);
        }
        fn on_error(&self, _error: FfiError) {}
    }

    #[test]
    fn coalesced_slots_o1_delivery_and_gen_purge() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let done_cvar = Arc::new((Mutex::new(0usize), Condvar::new()));
        let listener = Arc::new(CoalesceProbeListener {
            cursors: Mutex::new(Vec::new()),
            monitors: Mutex::new(Vec::new()),
            stats: Mutex::new(Vec::new()),
            states: Mutex::new(Vec::new()),
            gate: Arc::clone(&gate),
            done_count: AtomicUsize::new(0),
            done_cvar: Arc::clone(&done_cvar),
        });
        let disp = CallbackDispatcher::spawn(listener.clone()).unwrap();

        // Block callback thread on VideoConfig so all following pushes coalesce while blocked.
        disp.push_for_gen(
            1,
            CallbackItem::VideoConfig(FfiVideoConfig {
                codec: FfiVideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                extradata: vec![],
            }),
        );
        std::thread::sleep(std::time::Duration::from_millis(20));

        // Stale gen=1 coalesced items should be purged by purge_before_gen(2), while gen=2 survives.
        for i in 0..1000u16 {
            disp.push_for_gen(
                1,
                CallbackItem::CursorState(FfiCursorState {
                    visible: true,
                    x: i,
                    y: i,
                    cursor_hash: i as u64,
                }),
            );
            disp.push_for_gen(
                1,
                CallbackItem::Stats(FfiSessionStats {
                    ewma_rtt_ms: i as f64,
                    last_rtt_ms: i as u64,
                    min_rtt_ms: 1,
                    rx_video_frames: i as u64,
                    tx_bytes: 0,
                    rx_bytes: i as u64,
                    rx_bitrate_kbps: i as u32,
                    rx_fps: 60.0,
                    reconnect_count: 0,
                    active_transport: Some(FfiTransportKind::Quic),
                    direct_path: FfiDirectPathKind::None,
                    direct_control_active: false,
                }),
            );
        }
        disp.purge_before_gen(2);

        for i in 0..50u16 {
            disp.push_for_gen(
                2,
                CallbackItem::CursorState(FfiCursorState {
                    visible: true,
                    x: 2000 + i,
                    y: 3000 + i,
                    cursor_hash: 9000 + i as u64,
                }),
            );
            disp.push_for_gen(
                2,
                CallbackItem::MonitorList(FfiMonitorList {
                    monitors: vec![FfiMonitorInfo {
                        index: i as u32,
                        name: format!("Mon-{i}"),
                        left: 0,
                        top: 0,
                        width: 1920,
                        height: 1080,
                        is_primary: true,
                    }],
                    active_index: i as u32,
                }),
            );
            disp.push_for_gen(
                2,
                CallbackItem::Stats(FfiSessionStats {
                    ewma_rtt_ms: 12.5,
                    last_rtt_ms: 100 + i as u64,
                    min_rtt_ms: 5,
                    rx_video_frames: 500 + i as u64,
                    tx_bytes: 0,
                    rx_bytes: 1024,
                    rx_bitrate_kbps: 8000,
                    rx_fps: 60.0,
                    reconnect_count: 0,
                    active_transport: Some(FfiTransportKind::Quic),
                    direct_path: FfiDirectPathKind::None,
                    direct_control_active: false,
                }),
            );
        }
        disp.push_for_gen(2, CallbackItem::StateChanged(FfiSessionState::Disconnected));

        {
            let mut g = gate.0.lock().unwrap();
            *g = true;
            gate.1.notify_all();
        }
        {
            let mut g = done_cvar.0.lock().unwrap();
            while *g == 0 {
                g = done_cvar.1.wait(g).unwrap();
            }
        }

        let cursors = listener.cursors.lock().unwrap();
        assert_eq!(cursors.len(), 1);
        assert_eq!(cursors[0].x, 2049);

        let monitors = listener.monitors.lock().unwrap();
        assert_eq!(monitors.len(), 1);
        assert_eq!(monitors[0].active_index, 49);

        let stats = listener.stats.lock().unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].last_rtt_ms, 149);
    }
}
