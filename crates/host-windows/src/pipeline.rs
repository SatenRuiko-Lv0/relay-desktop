use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use tokio::sync::Notify;

/// Result of a blocking pop that may also wake when the consumer enters idle mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingPop<T> {
    Item(T),
    Idle,
    Closed,
}

/// Default bounded capacity for single-direction host media pipeline stages (`cap = 2`, drop-oldest).
pub const PIPELINE_CHANNEL_CAP: usize = 2;

/// Single-direction bounded channel (`cap = 2` by default) that drops the **oldest** queued item
/// when full so latency never accumulates under slow encoding or congested transport.
pub struct BoundedDropOldestChannel<T> {
    cap: usize,
    queue: Mutex<VecDeque<T>>,
    queued_len: AtomicUsize,
    notify: Notify,
    condvar: Condvar,
    closed: AtomicBool,
    dropped_count: AtomicU64,
    pushed_count: AtomicU64,
    max_observed_depth: AtomicUsize,
}

impl<T> BoundedDropOldestChannel<T> {
    pub fn new(cap: usize) -> Arc<Self> {
        assert!(cap >= 1, "BoundedDropOldestChannel capacity must be >= 1");
        Arc::new(Self {
            cap,
            queue: Mutex::new(VecDeque::with_capacity(cap)),
            queued_len: AtomicUsize::new(0),
            notify: Notify::new(),
            condvar: Condvar::new(),
            closed: AtomicBool::new(false),
            dropped_count: AtomicU64::new(0),
            pushed_count: AtomicU64::new(0),
            max_observed_depth: AtomicUsize::new(0),
        })
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Pushes an item, evicting and returning the oldest element if at capacity.
    /// Returns `Err(item)` if the channel has been closed.
    pub fn push_returning_evicted(&self, item: T) -> Result<Option<T>, T> {
        if self.closed.load(Ordering::Acquire) {
            return Err(item);
        }
        let evicted;
        {
            let mut q = self.queue.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err(item);
            }
            evicted = if q.len() >= self.cap {
                let old = q.pop_front();
                self.dropped_count.fetch_add(1, Ordering::Relaxed);
                old
            } else {
                None
            };
            q.push_back(item);
            self.pushed_count.fetch_add(1, Ordering::Relaxed);
            let depth = q.len();
            self.queued_len.store(depth, Ordering::Release);
            self.max_observed_depth.fetch_max(depth, Ordering::Relaxed);
        }
        self.notify.notify_one();
        self.condvar.notify_one();
        Ok(evicted)
    }

    /// Pushes an item, evicting the oldest element if at capacity.
    /// Returns `Err(item)` if the channel has been closed.
    pub fn push(&self, item: T) -> Result<(), T> {
        self.push_returning_evicted(item).map(|_| ())
    }

    /// Pushes an item while preserving priority items (e.g. IDR keyframes or `VideoConfig`
    /// packets) ahead of stale non-priority items (P-frames) when the queue is full:
    /// - If `item` is priority: evicts the oldest non-priority item if any, otherwise evicts the
    ///   oldest priority item so the freshest keyframe wins.
    /// - If `item` is non-priority: evicts the oldest non-priority item if any and enqueues `item`;
    ///   if every queued slot holds a priority item, drops and returns `item` itself (`Ok(Some(item))`)
    ///   so a P-frame never evicts a pending IDR or `VideoConfig`!
    ///
    /// Returns `Err(item)` if the channel has been closed.
    pub fn push_preserving_priority<F>(&self, item: T, is_priority: F) -> Result<Option<T>, T>
    where
        F: Fn(&T) -> bool,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(item);
        }
        let item_is_prio = is_priority(&item);
        let evicted;
        {
            let mut q = self.queue.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err(item);
            }
            if q.len() >= self.cap {
                if let Some(pos) = q.iter().position(|existing| !is_priority(existing)) {
                    evicted = q.remove(pos);
                    self.dropped_count.fetch_add(1, Ordering::Relaxed);
                    q.push_back(item);
                } else if item_is_prio {
                    evicted = q.pop_front();
                    self.dropped_count.fetch_add(1, Ordering::Relaxed);
                    q.push_back(item);
                } else {
                    self.dropped_count.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(item));
                }
            } else {
                evicted = None;
                q.push_back(item);
            }
            self.pushed_count.fetch_add(1, Ordering::Relaxed);
            let depth = q.len();
            self.queued_len.store(depth, Ordering::Release);
            self.max_observed_depth.fetch_max(depth, Ordering::Relaxed);
        }
        self.notify.notify_one();
        self.condvar.notify_one();
        Ok(evicted)
    }

    /// GOP-safe bounded enqueue for encoded video packets:
    /// - When full and `item` is non-priority (P-frame): drops `item` itself (`Ok(Some(item))`)
    ///   instead of evicting the oldest queued P-frame, preventing broken GOP references from
    ///   escaping before `drop_p_until_idr` is observed.
    /// - When full and `item` is priority (`VideoConfig` or `IDR`): evicts the newest tail
    ///   non-priority item if present (otherwise oldest priority item) and pushes `item`.
    pub fn push_gop_safe<F>(&self, item: T, is_priority: F) -> Result<Option<T>, T>
    where
        F: Fn(&T) -> bool,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(item);
        }
        let item_is_prio = is_priority(&item);
        let evicted;
        {
            let mut q = self.queue.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err(item);
            }
            if q.len() >= self.cap {
                if !item_is_prio {
                    self.dropped_count.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(item));
                }
                if let Some(pos) = q.iter().rposition(|existing| !is_priority(existing)) {
                    evicted = q.remove(pos);
                } else {
                    evicted = q.pop_front();
                }
                self.dropped_count.fetch_add(1, Ordering::Relaxed);
                q.push_back(item);
            } else {
                evicted = None;
                q.push_back(item);
            }
            self.pushed_count.fetch_add(1, Ordering::Relaxed);
            let depth = q.len();
            self.queued_len.store(depth, Ordering::Release);
            self.max_observed_depth.fetch_max(depth, Ordering::Relaxed);
        }
        self.notify.notify_one();
        self.condvar.notify_one();
        Ok(evicted)
    }

    /// Drops all currently queued items without closing the channel (used on disconnect or live
    /// monitor switch to prevent stale frames from crossing session/display boundaries).
    pub fn clear(&self) {
        {
            let mut q = self.queue.lock().unwrap();
            let dropped = q.len() as u64;
            if dropped > 0 {
                q.clear();
                self.queued_len.store(0, Ordering::Release);
                self.dropped_count.fetch_add(dropped, Ordering::Relaxed);
            }
        }
        self.condvar.notify_all();
    }

    /// Non-blocking pop from the front of the queue.
    pub fn try_pop(&self) -> Option<T> {
        let mut q = self.queue.lock().unwrap();
        let item = q.pop_front();
        if item.is_some() {
            self.queued_len.store(q.len(), Ordering::Release);
        }
        item
    }

    /// Blocking pop for dedicated OS capture/encode threads.
    pub fn pop_blocking(&self) -> Option<T> {
        let mut q = self.queue.lock().unwrap();
        loop {
            if let Some(item) = q.pop_front() {
                self.queued_len.store(q.len(), Ordering::Release);
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            q = self.condvar.wait(q).unwrap();
        }
    }

    /// Blocking pop that yields [`BlockingPop::Idle`] when the queue is empty and
    /// `should_yield_idle()` becomes `true` (used to release GPU encoder VRAM on disconnect
    /// without spinning when idle).
    pub fn pop_blocking_or_idle<F>(&self, mut should_yield_idle: F) -> BlockingPop<T>
    where
        F: FnMut() -> bool,
    {
        let mut q = self.queue.lock().unwrap();
        loop {
            if let Some(item) = q.pop_front() {
                self.queued_len.store(q.len(), Ordering::Release);
                return BlockingPop::Item(item);
            }
            if self.closed.load(Ordering::Acquire) {
                return BlockingPop::Closed;
            }
            if should_yield_idle() {
                return BlockingPop::Idle;
            }
            q = self.condvar.wait(q).unwrap();
        }
    }

    /// Async pop that waits until an item is available or the channel is closed and empty.
    pub async fn pop(&self) -> Option<T> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut q = self.queue.lock().unwrap();
                if let Some(item) = q.pop_front() {
                    self.queued_len.store(q.len(), Ordering::Release);
                    return Some(item);
                }
                if self.closed.load(Ordering::Acquire) {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Closes the channel and wakes any waiting consumer.
    pub fn close(&self) {
        let _q = self.queue.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
        self.condvar.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Lock-free current queue depth updated inside every push/pop/clear path.
    pub fn len(&self) -> usize {
        self.queued_len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped_count.load(Ordering::Relaxed)
    }

    pub fn pushed_count(&self) -> u64 {
        self.pushed_count.load(Ordering::Relaxed)
    }

    pub fn max_observed_depth(&self) -> usize {
        self.max_observed_depth.load(Ordering::Relaxed)
    }
}

/// Computes a fast 4-lane unrolled 64-bit FNV-1a hash over a frame buffer so even a 1-pixel
/// change immediately invalidates static-frame skipping while maximizing CPU memory bandwidth.
pub fn hash_frame_bytes(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut h0: u64 = OFFSET;
    let mut h1: u64 = OFFSET ^ 0x9e37_79b9_7f4a_7c15;
    let mut h2: u64 = OFFSET ^ 0xc2b2_ae3d_27d4_eb4f;
    let mut h3: u64 = OFFSET ^ 0x1656_67b1_9e37_79f9;

    let chunks32 = bytes.chunks_exact(32);
    let rem = chunks32.remainder();
    for chunk in chunks32 {
        let v0 = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let v1 = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let v2 = u64::from_le_bytes(chunk[16..24].try_into().unwrap());
        let v3 = u64::from_le_bytes(chunk[24..32].try_into().unwrap());
        h0 = (h0 ^ v0).wrapping_mul(PRIME);
        h1 = (h1 ^ v1).wrapping_mul(PRIME);
        h2 = (h2 ^ v2).wrapping_mul(PRIME);
        h3 = (h3 ^ v3).wrapping_mul(PRIME);
    }

    let mut hash = h0
        ^ h1.rotate_left(13)
        ^ h2.rotate_left(29)
        ^ h3.rotate_left(47);
    hash = hash.wrapping_mul(PRIME);

    let chunks8 = rem.chunks_exact(8);
    let tail = chunks8.remainder();
    for chunk in chunks8 {
        let v = u64::from_le_bytes(chunk.try_into().unwrap());
        hash = (hash ^ v).wrapping_mul(PRIME);
    }
    for &b in tail {
        hash = (hash ^ b as u64).wrapping_mul(PRIME);
    }
    hash
}

/// Fast strided-probe + SIMD row equality verification against a cached `prev` BGRA buffer.
/// Samples 16 evenly-spaced rows first to reject active motion immediately, then verifies the
/// remaining rows via slice equality so static frames avoid heap allocation and FNV-1a hashing.
pub fn check_strided_then_full_rows<'a, F>(
    prev: &[u8],
    dst_stride: usize,
    height: usize,
    mut row_at: F,
) -> bool
where
    F: FnMut(usize) -> &'a [u8],
{
    if height == 0 || dst_stride == 0 || prev.len() < dst_stride.saturating_mul(height) {
        return false;
    }
    let step = (height / 16).max(1);
    let mut y = 0usize;
    while y < height {
        let prev_row = &prev[y * dst_stride..(y + 1) * dst_stride];
        if row_at(y) != prev_row {
            return false;
        }
        y += step;
    }
    for row_idx in 0..height {
        if row_idx % step == 0 {
            continue;
        }
        let prev_row = &prev[row_idx * dst_stride..(row_idx + 1) * dst_stride];
        if row_at(row_idx) != prev_row {
            return false;
        }
    }
    true
}

/// Verifies whether all pixels inside `rects` (`(left, top, right, bottom)`) match `prev`,
/// enabling near-zero-CPU static verification when DXGI reports dirty rects for unchanged/cursor updates.
pub fn dirty_rects_unchanged<'a, F>(
    prev: &[u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    rects: &[(i32, i32, i32, i32)],
    mut row_at: F,
) -> bool
where
    F: FnMut(usize) -> &'a [u8],
{
    if prev.len() < dst_stride.saturating_mul(height) || dst_stride < width.saturating_mul(4) {
        return false;
    }
    for &(l, t, r, b) in rects {
        let x0 = l.max(0) as usize;
        let y0 = t.max(0) as usize;
        let x1 = (r.max(0) as usize).min(width);
        let y1 = (b.max(0) as usize).min(height);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        let byte_start = x0 * 4;
        let byte_end = x1 * 4;
        for y in y0..y1 {
            let prev_slice = &prev[y * dst_stride + byte_start..y * dst_stride + byte_end];
            let curr_row = row_at(y);
            if curr_row.len() < byte_end || &curr_row[byte_start..byte_end] != prev_slice {
                return false;
            }
        }
    }
    true
}

/// Pending encode decision returned by [`StaticFrameFilter::check_encode`], committed via
/// [`StaticFrameFilter::commit_encoded`] only after encoding succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticFrameDecision {
    pub frame_hash: u64,
    pub width: u16,
    pub height: u16,
}

/// Decides whether a captured frame should be encoded or skipped due to being identical to the
/// previously encoded frame.
///
/// Guarantees:
/// - The very first frame of a session is NEVER skipped.
/// - Frames with a pending `force_idr` or dimension change are NEVER skipped.
#[derive(Debug, Default)]
pub struct StaticFrameFilter {
    last_encoded_hash: Option<u64>,
    last_dims: Option<(u16, u16)>,
    skipped_count: u64,
    encoded_count: u64,
}

impl StaticFrameFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates whether a frame needs encoding without mutating `last_encoded_hash`.
    /// Call [`Self::commit_encoded`] only after `encode_to_size` succeeds, or
    /// [`Self::record_skipped`] when `None` is returned.
    pub fn check_encode(
        &self,
        frame_hash: u64,
        width: u16,
        height: u16,
        force_idr: bool,
    ) -> Option<StaticFrameDecision> {
        let dims_changed = self.last_dims != Some((width, height));
        let first_frame = self.last_encoded_hash.is_none();
        if first_frame || force_idr || dims_changed || self.last_encoded_hash != Some(frame_hash) {
            Some(StaticFrameDecision {
                frame_hash,
                width,
                height,
            })
        } else {
            None
        }
    }

    pub fn commit_encoded(&mut self, decision: StaticFrameDecision) {
        self.last_encoded_hash = Some(decision.frame_hash);
        self.last_dims = Some((decision.width, decision.height));
        self.encoded_count += 1;
    }

    pub fn record_skipped(&mut self) {
        self.skipped_count += 1;
    }

    pub fn should_encode(
        &mut self,
        frame_hash: u64,
        width: u16,
        height: u16,
        force_idr: bool,
    ) -> bool {
        if let Some(decision) = self.check_encode(frame_hash, width, height, force_idr) {
            self.commit_encoded(decision);
            true
        } else {
            self.record_skipped();
            false
        }
    }

    pub fn reset(&mut self) {
        self.last_encoded_hash = None;
        self.last_dims = None;
    }

    pub fn skipped_count(&self) -> u64 {
        self.skipped_count
    }

    pub fn encoded_count(&self) -> u64 {
        self.encoded_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_channel_drops_oldest_and_keeps_latest_two() {
        let ch = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);
        for seq in 1..=10u32 {
            ch.push(seq).unwrap();
        }
        assert_eq!(ch.dropped_count(), 8);
        assert_eq!(ch.max_observed_depth(), 2);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch.pop().await, Some(9));
        assert_eq!(ch.pop().await, Some(10));
    }

    #[test]
    fn static_frame_filter_never_skips_first_and_wakes_on_single_pixel() {
        let mut filter = StaticFrameFilter::new();
        let mut frame = vec![0x20u8; 64 * 64 * 4];
        let h1 = hash_frame_bytes(&frame);

        assert!(filter.should_encode(h1, 64, 64, false));
        for _ in 0..19 {
            assert!(!filter.should_encode(h1, 64, 64, false));
        }
        assert_eq!(filter.encoded_count(), 1);
        assert_eq!(filter.skipped_count(), 19);

        // Single pixel change wakes immediately
        frame[100] ^= 0x01;
        let h2 = hash_frame_bytes(&frame);
        assert_ne!(h1, h2);
        assert!(filter.should_encode(h2, 64, 64, false));
        assert_eq!(filter.encoded_count(), 2);
    }

    #[test]
    fn static_frame_filter_force_idr_bypasses_skip() {
        let mut filter = StaticFrameFilter::new();
        let h = 0x1234_5678_9abc_def0;
        assert!(filter.should_encode(h, 64, 64, false));
        assert!(!filter.should_encode(h, 64, 64, false));
        assert!(filter.should_encode(h, 64, 64, true));
    }

    #[test]
    fn static_frame_filter_does_not_commit_hash_on_encode_failure() {
        let mut filter = StaticFrameFilter::new();
        let h1 = 0x1111_2222_3333_4444;
        let h2 = 0x5555_6666_7777_8888;

        // First frame fails to encode -> must NOT commit h1; next identical frame still encodes.
        let d1 = filter.check_encode(h1, 1280, 720, false).expect("first frame must encode");
        assert_eq!(filter.encoded_count(), 0);
        assert_eq!(filter.skipped_count(), 0);

        let d1_retry = filter
            .check_encode(h1, 1280, 720, false)
            .expect("uncommitted failed frame must NOT be skipped");
        assert_eq!(d1, d1_retry);
        filter.commit_encoded(d1_retry);
        assert_eq!(filter.encoded_count(), 1);

        // Identical frame after successful encode IS skipped.
        assert!(filter.check_encode(h1, 1280, 720, false).is_none());
        filter.record_skipped();
        assert_eq!(filter.skipped_count(), 1);

        // New frame h2 fails to encode -> must NOT overwrite h1; next identical h2 STILL encodes!
        let d2 = filter.check_encode(h2, 1280, 720, false).expect("changed frame must encode");
        let d2_retry = filter
            .check_encode(h2, 1280, 720, false)
            .expect("failed h2 must NOT be permanently skipped");
        assert_eq!(d2, d2_retry);
        filter.commit_encoded(d2_retry);
        assert_eq!(filter.encoded_count(), 2);
        assert!(filter.check_encode(h2, 1280, 720, false).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bounded_channel_async_pop_close_never_loses_wakeup() {
        for _ in 0..500 {
            let ch = BoundedDropOldestChannel::<u32>::new(PIPELINE_CHANNEL_CAP);
            let ch2 = Arc::clone(&ch);
            let pop_task = tokio::spawn(async move { ch2.pop().await });
            tokio::task::yield_now().await;
            ch.close();
            let res = tokio::time::timeout(std::time::Duration::from_secs(2), pop_task)
                .await
                .expect("async pop()+close() must not deadlock")
                .unwrap();
            assert_eq!(res, None);
        }
    }

    #[test]
    fn bounded_channel_blocking_pop_close_never_loses_wakeup() {
        for _ in 0..500 {
            let ch = BoundedDropOldestChannel::<u32>::new(PIPELINE_CHANNEL_CAP);
            let ch2 = Arc::clone(&ch);
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let res = ch2.pop_blocking();
                let _ = tx.send(res);
            });
            std::thread::yield_now();
            ch.close();
            let res = rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("pop_blocking()+close() must not deadlock");
            assert_eq!(res, None);
            handle.join().unwrap();
        }
    }

    #[test]
    fn bounded_channel_push_returning_evicted_reports_oldest_drop() {
        let ch = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);
        assert_eq!(ch.push_returning_evicted(1u32), Ok(None));
        assert_eq!(ch.push_returning_evicted(2), Ok(None));
        assert_eq!(ch.push_returning_evicted(3), Ok(Some(1)));
        assert_eq!(ch.push_returning_evicted(4), Ok(Some(2)));
        assert_eq!(ch.try_pop(), Some(3));
        assert_eq!(ch.try_pop(), Some(4));
        ch.close();
        assert_eq!(ch.push_returning_evicted(5), Err(5));
    }

    #[test]
    fn bounded_channel_push_preserving_priority_protects_idr_and_video_config() {
        #[derive(Debug, PartialEq, Eq)]
        struct Pkt {
            id: u32,
            priority: bool,
        }
        let ch = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);

        // Enqueue an IDR (priority) followed by a P-frame.
        assert_eq!(
            ch.push_preserving_priority(Pkt { id: 1, priority: true }, |p| p.priority),
            Ok(None)
        );
        assert_eq!(
            ch.push_preserving_priority(Pkt { id: 2, priority: false }, |p| p.priority),
            Ok(None)
        );

        // Flood with P-frames: oldest P-frame must be evicted while IDR(1) stays preserved!
        for seq in 3..=10u32 {
            let ev = ch
                .push_preserving_priority(Pkt { id: seq, priority: false }, |p| p.priority)
                .unwrap();
            assert_eq!(ev, Some(Pkt { id: seq - 1, priority: false }));
        }
        assert_eq!(ch.len(), 2);

        // A second priority item (VideoConfig/IDR 11) evicts the remaining P-frame (10), keeping IDR(1) & IDR(11).
        let ev_p = ch
            .push_preserving_priority(Pkt { id: 11, priority: true }, |p| p.priority)
            .unwrap();
        assert_eq!(ev_p, Some(Pkt { id: 10, priority: false }));

        // When all slots hold priority items, an incoming P-frame is dropped itself instead of evicting an IDR!
        let dropped_self = ch
            .push_preserving_priority(Pkt { id: 12, priority: false }, |p| p.priority)
            .unwrap();
        assert_eq!(dropped_self, Some(Pkt { id: 12, priority: false }));

        // When all slots hold priority items, a newer priority item evicts the oldest priority item.
        let ev_old_idr = ch
            .push_preserving_priority(Pkt { id: 13, priority: true }, |p| p.priority)
            .unwrap();
        assert_eq!(ev_old_idr, Some(Pkt { id: 1, priority: true }));

        assert_eq!(ch.try_pop(), Some(Pkt { id: 11, priority: true }));
        assert_eq!(ch.try_pop(), Some(Pkt { id: 13, priority: true }));

        // clear() drops queued items without closing the channel.
        ch.push_preserving_priority(Pkt { id: 20, priority: true }, |p| p.priority)
            .unwrap();
        ch.clear();
        assert!(ch.is_empty());
        assert!(!ch.is_closed());
        ch.push_preserving_priority(Pkt { id: 21, priority: false }, |p| p.priority)
            .unwrap();
        assert_eq!(ch.try_pop(), Some(Pkt { id: 21, priority: false }));
    }

    #[test]
    fn fast_strided_and_dirty_rect_verification_detects_static_vs_single_pixel_change() {
        let w = 128usize;
        let h = 64usize;
        let stride = w * 4;
        let prev = vec![0x33u8; stride * h];
        let mut curr = prev.clone();

        // Identical frame passes strided+full check and dirty-rect check
        assert!(check_strided_then_full_rows(&prev, stride, h, |y| {
            &curr[y * stride..(y + 1) * stride]
        }));
        assert!(dirty_rects_unchanged(
            &prev,
            stride,
            w,
            h,
            &[(10, 10, 40, 30)],
            |y| &curr[y * stride..(y + 1) * stride]
        ));

        // 1-pixel mutation on an off-stride row (row 3) is caught by full verification & dirty-rect check
        curr[3 * stride + 20 * 4] ^= 0x01;
        assert!(!check_strided_then_full_rows(&prev, stride, h, |y| {
            &curr[y * stride..(y + 1) * stride]
        }));
        assert!(!dirty_rects_unchanged(
            &prev,
            stride,
            w,
            h,
            &[(18, 2, 24, 5)],
            |y| &curr[y * stride..(y + 1) * stride]
        ));
        // Unrelated dirty rect does not false-positive
        assert!(dirty_rects_unchanged(
            &prev,
            stride,
            w,
            h,
            &[(50, 20, 80, 40)],
            |y| &curr[y * stride..(y + 1) * stride]
        ));
    }

    #[test]
    fn lock_free_len_matches_all_queue_operations() {
        let ch = BoundedDropOldestChannel::new(2);
        assert_eq!(ch.len(), 0);
        ch.push(1u32).unwrap();
        assert_eq!(ch.len(), 1);
        ch.push(2u32).unwrap();
        assert_eq!(ch.len(), 2);
        ch.push(3u32).unwrap();
        assert_eq!(ch.len(), 2);
        assert_eq!(ch.try_pop(), Some(2));
        assert_eq!(ch.len(), 1);
        ch.push_preserving_priority(4u32, |v| *v >= 10).unwrap();
        assert_eq!(ch.len(), 2);
        ch.clear();
        assert_eq!(ch.len(), 0);
        assert!(ch.is_empty());
    }

    #[test]
    fn push_gop_safe_drops_incoming_pframe_and_evicts_tail_pframe_for_idr() {
        #[derive(Debug, PartialEq, Eq)]
        struct Pkt {
            id: u32,
            priority: bool,
        }
        let ch = BoundedDropOldestChannel::new(2);
        assert_eq!(ch.push_gop_safe(Pkt { id: 1, priority: false }, |p| p.priority), Ok(None));
        assert_eq!(ch.push_gop_safe(Pkt { id: 2, priority: false }, |p| p.priority), Ok(None));
        // Incoming P(3) must be dropped itself rather than evicting head P(1).
        assert_eq!(
            ch.push_gop_safe(Pkt { id: 3, priority: false }, |p| p.priority),
            Ok(Some(Pkt { id: 3, priority: false }))
        );
        // Incoming IDR(10) evicts tail P(2), preserving head P(1).
        assert_eq!(
            ch.push_gop_safe(Pkt { id: 10, priority: true }, |p| p.priority),
            Ok(Some(Pkt { id: 2, priority: false }))
        );
        assert_eq!(ch.try_pop(), Some(Pkt { id: 1, priority: false }));
        assert_eq!(ch.try_pop(), Some(Pkt { id: 10, priority: true }));
    }
}
