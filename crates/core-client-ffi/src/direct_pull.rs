//! Zero-copy Rust → Android `DirectByteBuffer` video pull queue and JNI entrypoint.
//!
//! When enabled via `SessionController::enable_direct_video_pull(true)`, `forward_session_events`
//! pushes video frames and GOP discontinuity markers into [`DirectVideoQueue`] instead of routing
//! multi-hundred-kilobyte `Vec<u8>` buffers through UniFFI's per-frame callback allocation path.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const MAX_NON_IDR_QUEUE: usize = 180;
const MAX_IDR_QUEUE: usize = 16;
pub const MAX_DIRECT_PACKET_BYTES: usize = 16 * 1024 * 1024;

pub const DIRECT_PULL_STATUS_TIMEOUT: i32 = 0;
pub const DIRECT_PULL_STATUS_FRAME: i32 = 1;
pub const DIRECT_PULL_STATUS_DISCONTINUITY: i32 = 2;
pub const DIRECT_PULL_STATUS_CLOSED: i32 = -1;
pub const DIRECT_PULL_STATUS_BUFFER_TOO_SMALL: i32 = -2;

#[derive(Debug, Clone)]
pub struct DirectVideoPacket {
    pub session_gen: u64,
    pub required_barrier: u64,
    pub seq_id: u32,
    pub timestamp_us: u64,
    pub is_idr: bool,
    pub is_discontinuity: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectPollResult {
    Frame {
        seq_id: u32,
        timestamp_us: u64,
        is_idr: bool,
        len: usize,
    },
    Discontinuity {
        last_seq_id: u32,
    },
    BufferTooSmall {
        required_len: usize,
    },
    Timeout,
    Closed,
}

struct QueueInner {
    queue: VecDeque<DirectVideoPacket>,
    non_idr_count: usize,
    idr_count: usize,
    min_session_gen: u64,
    issued_barrier: u64,
    completed_barrier: u64,
    awaiting_idr_after_drop: bool,
    closed: bool,
}

pub struct DirectVideoQueue {
    inner: Mutex<QueueInner>,
    cvar: Condvar,
}

impl std::fmt::Debug for DirectVideoQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("DirectVideoQueue")
            .field("queued", &g.queue.len())
            .field("issued_barrier", &g.issued_barrier)
            .field("completed_barrier", &g.completed_barrier)
            .field("closed", &g.closed)
            .finish()
    }
}

impl Default for DirectVideoQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII barrier guard ensuring a queued `DirectPullBarrier` always completes even if dropped
/// on shutdown, stale-generation rejection, or panic.
#[derive(Debug)]
pub struct DirectPullBarrierGuard {
    seq: u64,
    queue: Arc<DirectVideoQueue>,
}

impl Drop for DirectPullBarrierGuard {
    fn drop(&mut self) {
        self.queue.complete_barrier(self.seq);
    }
}

impl DirectVideoQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                queue: VecDeque::with_capacity(64),
                non_idr_count: 0,
                idr_count: 0,
                min_session_gen: 0,
                issued_barrier: 0,
                completed_barrier: 0,
                awaiting_idr_after_drop: false,
                closed: false,
            }),
            cvar: Condvar::new(),
        }
    }

    pub fn allocate_barrier(self: &Arc<Self>, session_gen: u64) -> Option<DirectPullBarrierGuard> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || (session_gen != 0 && session_gen < g.min_session_gen) {
            return None;
        }
        g.issued_barrier = g.issued_barrier.saturating_add(1);
        Some(DirectPullBarrierGuard {
            seq: g.issued_barrier,
            queue: Arc::clone(self),
        })
    }

    pub fn complete_barrier(&self, seq: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if seq > g.completed_barrier {
            g.completed_barrier = seq;
            self.cvar.notify_all();
        }
    }

    pub fn reopen(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = false;
    }

    pub fn purge_before_gen(&self, min_gen: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if min_gen < g.min_session_gen {
            return;
        }
        if min_gen == g.min_session_gen {
            if g.completed_barrier < g.issued_barrier {
                g.completed_barrier = g.issued_barrier;
                self.cvar.notify_all();
            }
            return;
        }
        g.min_session_gen = min_gen;
        let mut kept = VecDeque::with_capacity(g.queue.len());
        let mut non_idr = 0usize;
        let mut idr = 0usize;
        while let Some(pkt) = g.queue.pop_front() {
            if pkt.session_gen != 0 && pkt.session_gen < min_gen {
                continue;
            }
            if !pkt.is_discontinuity {
                if pkt.is_idr {
                    idr += 1;
                } else {
                    non_idr += 1;
                }
            }
            kept.push_back(pkt);
        }
        g.queue = kept;
        g.non_idr_count = non_idr;
        g.idr_count = idr;
        g.completed_barrier = g.completed_barrier.max(g.issued_barrier);
        g.awaiting_idr_after_drop = false;
        self.cvar.notify_all();
    }

    pub fn close_and_clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        g.queue.clear();
        g.non_idr_count = 0;
        g.idr_count = 0;
        g.completed_barrier = g.issued_barrier;
        g.awaiting_idr_after_drop = false;
        self.cvar.notify_all();
    }

    fn flush_non_idr_locked(g: &mut QueueInner) {
        if g.non_idr_count == 0 {
            return;
        }
        g.queue.retain(|p| p.is_discontinuity || p.is_idr);
        g.non_idr_count = 0;
    }

    fn drop_before_index_locked(g: &mut QueueInner, cutoff_idx: usize) {
        let mut kept = VecDeque::with_capacity(g.queue.len().saturating_sub(cutoff_idx));
        let mut non_idr = 0usize;
        let mut idr = 0usize;
        for (idx, pkt) in g.queue.drain(..).enumerate() {
            if idx < cutoff_idx {
                continue;
            }
            if !pkt.is_discontinuity {
                if pkt.is_idr {
                    idr += 1;
                } else {
                    non_idr += 1;
                }
            }
            kept.push_back(pkt);
        }
        g.queue = kept;
        g.non_idr_count = non_idr;
        g.idr_count = idr;
    }

    pub fn push_discontinuity(&self, session_gen: u64, last_seq_id: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || (session_gen != 0 && session_gen < g.min_session_gen) {
            return;
        }
        Self::flush_non_idr_locked(&mut g);
        g.awaiting_idr_after_drop = true;
        let required_barrier = g.issued_barrier;
        if let Some(last) = g.queue.back_mut() {
            if last.is_discontinuity && last.session_gen == session_gen {
                last.seq_id = last_seq_id;
                last.required_barrier = last.required_barrier.max(required_barrier);
                self.cvar.notify_one();
                return;
            }
        }
        g.queue.push_back(DirectVideoPacket {
            session_gen,
            required_barrier,
            seq_id: last_seq_id,
            timestamp_us: u64::MAX,
            is_idr: false,
            is_discontinuity: true,
            data: Vec::new(),
        });
        self.cvar.notify_one();
    }

    pub fn push_frame(
        &self,
        session_gen: u64,
        seq_id: u32,
        timestamp_us: u64,
        is_idr: bool,
        data: Vec<u8>,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || (session_gen != 0 && session_gen < g.min_session_gen) {
            return;
        }
        let required_barrier = g.issued_barrier;
        if data.len() > MAX_DIRECT_PACKET_BYTES {
            Self::flush_non_idr_locked(&mut g);
            g.awaiting_idr_after_drop = true;
            if let Some(last) = g.queue.back_mut() {
                if last.is_discontinuity && last.session_gen == session_gen {
                    last.seq_id = seq_id;
                    last.required_barrier = last.required_barrier.max(required_barrier);
                    self.cvar.notify_one();
                    return;
                }
            }
            g.queue.push_back(DirectVideoPacket {
                session_gen,
                required_barrier,
                seq_id,
                timestamp_us: u64::MAX,
                is_idr: false,
                is_discontinuity: true,
                data: Vec::new(),
            });
            self.cvar.notify_one();
            return;
        }
        if is_idr {
            g.awaiting_idr_after_drop = false;
            while g.idr_count >= MAX_IDR_QUEUE {
                // Evict the oldest IDR together with all trailing P-frames ahead of the
                // second-oldest IDR so MediaCodec never receives headless P-frames.
                let mut idr_positions = g
                    .queue
                    .iter()
                    .enumerate()
                    .filter_map(|(i, p)| (!p.is_discontinuity && p.is_idr).then_some(i));
                let _oldest = idr_positions.next();
                if let Some(second_idr) = idr_positions.next() {
                    Self::drop_before_index_locked(&mut g, second_idr);
                } else {
                    g.queue.clear();
                    g.non_idr_count = 0;
                    g.idr_count = 0;
                    break;
                }
            }
            g.idr_count += 1;
        } else {
            if g.awaiting_idr_after_drop {
                return;
            }
            if g.non_idr_count >= MAX_NON_IDR_QUEUE {
                // Jump to the newest queued IDR when available so we keep a complete GOP
                // without emitting a spurious discontinuity or tearing newer GOPs.
                if let Some(newest_idr_pos) = g
                    .queue
                    .iter()
                    .rposition(|p| !p.is_discontinuity && p.is_idr)
                {
                    Self::drop_before_index_locked(&mut g, newest_idr_pos);
                }
                if g.non_idr_count >= MAX_NON_IDR_QUEUE {
                    Self::flush_non_idr_locked(&mut g);
                    g.awaiting_idr_after_drop = true;
                    g.queue.push_back(DirectVideoPacket {
                        session_gen,
                        required_barrier,
                        seq_id,
                        timestamp_us: u64::MAX,
                        is_idr: false,
                        is_discontinuity: true,
                        data: Vec::new(),
                    });
                    self.cvar.notify_one();
                    return;
                }
            }
            g.non_idr_count += 1;
        }
        g.queue.push_back(DirectVideoPacket {
            session_gen,
            required_barrier,
            seq_id,
            timestamp_us,
            is_idr,
            is_discontinuity: false,
            data,
        });
        self.cvar.notify_one();
    }

    /// Waits up to `timeout` and copies the next video frame directly into `dst`.
    /// Leaves the packet at the front of the queue if `dst` is too small.
    pub fn poll_into_slice(&self, dst: &mut [u8], timeout: Duration) -> DirectPollResult {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if g.closed {
                return DirectPollResult::Closed;
            }
            let ready = g
                .queue
                .front()
                .is_some_and(|front| front.required_barrier <= g.completed_barrier);
            if ready {
                let front = g.queue.front().unwrap();
                if front.is_discontinuity {
                    let pkt = g.queue.pop_front().unwrap();
                    return DirectPollResult::Discontinuity {
                        last_seq_id: pkt.seq_id,
                    };
                }
                if front.data.len() > dst.len() {
                    return DirectPollResult::BufferTooSmall {
                        required_len: front.data.len(),
                    };
                }
                let pkt = g.queue.pop_front().unwrap();
                if pkt.is_idr {
                    g.idr_count = g.idr_count.saturating_sub(1);
                } else {
                    g.non_idr_count = g.non_idr_count.saturating_sub(1);
                }
                // Release mutex before memcpy and packet deallocation so Tokio producers never stall.
                drop(g);
                let len = pkt.data.len();
                dst[..len].copy_from_slice(&pkt.data);
                return DirectPollResult::Frame {
                    seq_id: pkt.seq_id,
                    timestamp_us: pkt.timestamp_us,
                    is_idr: pkt.is_idr,
                    len,
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return DirectPollResult::Timeout;
            }
            let (next_g, wait_res) = self
                .cvar
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            g = next_g;
            if g.closed {
                return DirectPollResult::Closed;
            }
            let still_blocked = g
                .queue
                .front()
                .is_none_or(|front| front.required_barrier > g.completed_barrier);
            if wait_res.timed_out() && still_blocked {
                return DirectPollResult::Timeout;
            }
        }
    }
}

fn registry() -> &'static RwLock<HashMap<u64, Arc<DirectVideoQueue>>> {
    static REG: OnceLock<RwLock<HashMap<u64, Arc<DirectVideoQueue>>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

pub fn register_queue(queue: Arc<DirectVideoQueue>) -> u64 {
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle, queue);
    handle
}

pub fn lookup_queue(handle: u64) -> Option<Arc<DirectVideoQueue>> {
    registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&handle)
        .cloned()
}

pub fn unregister_queue(handle: u64) {
    registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&handle);
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_remotedesktop_client_bridge_NativeVideoPull_nativePollFrame<
    'local,
>(
    mut env: jni::JNIEnv<'local>,
    _class: jni::objects::JClass<'local>,
    handle: jni::sys::jlong,
    dst: jni::objects::JByteBuffer<'local>,
    meta_out: jni::objects::JLongArray<'local>,
    timeout_ms: jni::sys::jint,
) -> jni::sys::jint {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if handle <= 0 {
            return DIRECT_PULL_STATUS_CLOSED;
        }
        let Some(queue) = lookup_queue(handle as u64) else {
            return DIRECT_PULL_STATUS_CLOSED;
        };
        let Ok(meta_len) = env.get_array_length(&meta_out) else {
            return DIRECT_PULL_STATUS_CLOSED;
        };
        if meta_len < 4 {
            return DIRECT_PULL_STATUS_CLOSED;
        }
        let Ok(ptr) = env.get_direct_buffer_address(&dst) else {
            return DIRECT_PULL_STATUS_CLOSED;
        };
        let Ok(cap) = env.get_direct_buffer_capacity(&dst) else {
            return DIRECT_PULL_STATUS_CLOSED;
        };
        if cap > isize::MAX as usize {
            return DIRECT_PULL_STATUS_CLOSED;
        }
        let timeout = Duration::from_millis(timeout_ms.clamp(0, 1_000) as u64);
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(ptr, cap) };

        match queue.poll_into_slice(dst_slice, timeout) {
            DirectPollResult::Frame {
                seq_id,
                timestamp_us,
                is_idr,
                len,
            } => {
                let meta = [
                    seq_id as jni::sys::jlong,
                    timestamp_us.min(i64::MAX as u64) as jni::sys::jlong,
                    if is_idr { 1 } else { 0 },
                    len as jni::sys::jlong,
                ];
                if env.set_long_array_region(&meta_out, 0, &meta).is_err() {
                    return DIRECT_PULL_STATUS_CLOSED;
                }
                DIRECT_PULL_STATUS_FRAME
            }
            DirectPollResult::Discontinuity { last_seq_id } => {
                let meta = [last_seq_id as jni::sys::jlong, 0, 0, 0];
                if env.set_long_array_region(&meta_out, 0, &meta).is_err() {
                    return DIRECT_PULL_STATUS_CLOSED;
                }
                DIRECT_PULL_STATUS_DISCONTINUITY
            }
            DirectPollResult::BufferTooSmall { required_len } => {
                let meta = [0, 0, 0, required_len as jni::sys::jlong];
                if env.set_long_array_region(&meta_out, 0, &meta).is_err() {
                    return DIRECT_PULL_STATUS_CLOSED;
                }
                DIRECT_PULL_STATUS_BUFFER_TOO_SMALL
            }
            DirectPollResult::Timeout => DIRECT_PULL_STATUS_TIMEOUT,
            DirectPollResult::Closed => DIRECT_PULL_STATUS_CLOSED,
        }
    }))
    .unwrap_or(DIRECT_PULL_STATUS_CLOSED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_video_queue_frame_buffer_too_small_discontinuity_purge_and_close() {
        let q = Arc::new(DirectVideoQueue::new());
        let h = register_queue(Arc::clone(&q));
        assert!(lookup_queue(h).is_some());

        // Stale gen purged cleanly.
        q.push_frame(1, 10, 100, true, vec![1, 2, 3, 4]);
        q.purge_before_gen(2);
        let mut buf = [0u8; 8];
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(5)),
            DirectPollResult::Timeout
        );

        // BufferTooSmall keeps packet intact at head of queue.
        q.push_frame(2, 11, 200, true, vec![9, 8, 7, 6, 5, 4]);
        let mut tiny = [0u8; 3];
        assert_eq!(
            q.poll_into_slice(&mut tiny, Duration::from_millis(5)),
            DirectPollResult::BufferTooSmall { required_len: 6 }
        );
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(5)),
            DirectPollResult::Frame {
                seq_id: 11,
                timestamp_us: 200,
                is_idr: true,
                len: 6,
            }
        );
        assert_eq!(&buf[..6], &[9, 8, 7, 6, 5, 4]);

        // Discontinuity flushes orphaned non-IDR frames and requires IDR afterward.
        q.push_frame(2, 12, 300, false, vec![1, 1]);
        q.push_discontinuity(2, 12);
        q.push_frame(2, 13, 400, false, vec![2, 2]);
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(5)),
            DirectPollResult::Discontinuity { last_seq_id: 12 }
        );
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(5)),
            DirectPollResult::Timeout
        );
        q.push_frame(2, 14, 500, true, vec![7, 7]);
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(5)),
            DirectPollResult::Frame {
                seq_id: 14,
                timestamp_us: 500,
                is_idr: true,
                len: 2,
            }
        );

        q.close_and_clear();
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(5)),
            DirectPollResult::Closed
        );
        unregister_queue(h);
        assert!(lookup_queue(h).is_none());
    }

    #[test]
    fn direct_video_queue_barrier_gates_delivery_until_completed_or_closed() {
        let q = Arc::new(DirectVideoQueue::new());
        let b1 = q.allocate_barrier(3).expect("active barrier");
        q.push_frame(3, 1, 100, true, vec![4, 3, 2, 1]);

        let mut buf = [0u8; 8];
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(10)),
            DirectPollResult::Timeout
        );

        // Dropping the RAII guard completes the barrier automatically.
        drop(b1);
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(10)),
            DirectPollResult::Frame {
                seq_id: 1,
                timestamp_us: 100,
                is_idr: true,
                len: 4,
            }
        );
        assert_eq!(&buf[..4], &[4, 3, 2, 1]);

        // Unblocks immediately on close_and_clear() even when gated behind an incomplete barrier.
        let b2 = q.allocate_barrier(3).expect("active barrier");
        q.push_frame(3, 2, 200, true, vec![5, 6]);
        let q_wait = Arc::clone(&q);
        let waiter = std::thread::spawn(move || {
            let mut dst = [0u8; 8];
            q_wait.poll_into_slice(&mut dst, Duration::from_secs(2))
        });
        std::thread::sleep(Duration::from_millis(15));
        q.close_and_clear();
        assert_eq!(waiter.join().unwrap(), DirectPollResult::Closed);
        drop(b2);

        // Stale session_gen returns None after purge_before_gen.
        q.reopen();
        q.purge_before_gen(10);
        assert!(q.allocate_barrier(9).is_none());
    }

    #[test]
    fn direct_video_queue_converts_oversized_packet_into_discontinuity() {
        let q = Arc::new(DirectVideoQueue::new());
        q.push_frame(1, 7, 100, false, vec![1, 2, 3]);
        q.push_frame(1, 8, 200, true, vec![0u8; MAX_DIRECT_PACKET_BYTES + 1]);
        let mut buf = [0u8; 16];
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(10)),
            DirectPollResult::Discontinuity { last_seq_id: 8 }
        );
        assert_eq!(
            q.poll_into_slice(&mut buf, Duration::from_millis(10)),
            DirectPollResult::Timeout
        );
    }

    #[test]
    fn direct_video_queue_idr_eviction_drops_trailing_pframes_and_overflow_jumps_to_newest_idr() {
        let q = Arc::new(DirectVideoQueue::new());
        // Push MAX_IDR_QUEUE GOPs, each with an IDR followed by a trailing P-frame.
        for gop in 0..MAX_IDR_QUEUE as u32 {
            q.push_frame(1, gop * 10 + 1, gop as u64 * 100, true, vec![0x65, gop as u8]);
            q.push_frame(1, gop * 10 + 2, gop as u64 * 100 + 10, false, vec![0x41, gop as u8]);
        }
        // Pushing one more IDR must evict GOP 0 (both IDR=1 and orphaned P=2), starting at IDR=11!
        q.push_frame(1, 999, 9999, true, vec![0x65, 0xFF]);
        let mut buf = [0u8; 16];
        let first = q.poll_into_slice(&mut buf, Duration::from_millis(10));
        assert_eq!(
            first,
            DirectPollResult::Frame {
                seq_id: 11,
                timestamp_us: 100,
                is_idr: true,
                len: 2,
            }
        );

        // Non-IDR overflow with a newer IDR already queued jumps to newest IDR without discontinuity.
        let q2 = Arc::new(DirectVideoQueue::new());
        q2.push_frame(1, 1, 10, true, vec![0x65, 1]);
        for seq in 2..=100u32 {
            q2.push_frame(1, seq, seq as u64 * 10, false, vec![0x41, seq as u8]);
        }
        // Newer complete GOP queued near tail.
        q2.push_frame(1, 500, 5000, true, vec![0x65, 2]);
        for seq in 501..=581u32 {
            q2.push_frame(1, seq, seq as u64 * 10, false, vec![0x41, (seq % 200) as u8]);
        }
        // Pushing the 181st non-IDR jumps directly to IDR=500 instead of emitting Discontinuity!
        q2.push_frame(1, 582, 5820, false, vec![0x41, 0xEE]);
        assert_eq!(
            q2.poll_into_slice(&mut buf, Duration::from_millis(10)),
            DirectPollResult::Frame {
                seq_id: 500,
                timestamp_us: 5000,
                is_idr: true,
                len: 2,
            }
        );
    }
}
