use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use tokio::sync::Notify;

/// Default bounded capacity for single-direction host media pipeline stages (`cap = 2`, drop-oldest).
pub const PIPELINE_CHANNEL_CAP: usize = 2;

/// Single-direction bounded channel (`cap = 2` by default) that drops the **oldest** queued item
/// when full so latency never accumulates under slow encoding or congested transport.
pub struct BoundedDropOldestChannel<T> {
    cap: usize,
    queue: Mutex<VecDeque<T>>,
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

    /// Non-blocking pop from the front of the queue.
    pub fn try_pop(&self) -> Option<T> {
        self.queue.lock().unwrap().pop_front()
    }

    /// Blocking pop for dedicated OS capture/encode threads.
    pub fn pop_blocking(&self) -> Option<T> {
        let mut q = self.queue.lock().unwrap();
        loop {
            if let Some(item) = q.pop_front() {
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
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

    pub fn len(&self) -> usize {
        self.queue.lock().unwrap().len()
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

/// Computes a fast, full-buffer 64-bit FNV-1a hash over a frame buffer so even a 1-pixel change
/// immediately invalidates static-frame skipping.
pub fn hash_frame_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let chunks = bytes.chunks_exact(8);
    let rem = chunks.remainder();
    for chunk in chunks {
        let v = u64::from_le_bytes(chunk.try_into().unwrap());
        hash ^= v;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for &b in rem {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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

    pub fn should_encode(
        &mut self,
        frame_hash: u64,
        width: u16,
        height: u16,
        force_idr: bool,
    ) -> bool {
        let dims_changed = self.last_dims != Some((width, height));
        let first_frame = self.last_encoded_hash.is_none();
        if first_frame || force_idr || dims_changed || self.last_encoded_hash != Some(frame_hash) {
            self.last_encoded_hash = Some(frame_hash);
            self.last_dims = Some((width, height));
            self.encoded_count += 1;
            true
        } else {
            self.skipped_count += 1;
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
}
