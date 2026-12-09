use std::collections::VecDeque;
use std::time::Duration;

use core_proto::PingPong;
use tokio::time::Instant;

/// Canonical heartbeat interval (`2s`).
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// Canonical heartbeat inactivity timeout (`25s`, tolerating cold cross-border proxy spikes).
pub const DEFAULT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(25);

/// Canonical EWMA smoothing factor (`alpha = 0.125`, matching TCP SRTT).
pub const EWMA_ALPHA: f64 = 0.125;

const MAX_OUTSTANDING_PINGS: usize = 32;

/// Tracks 2s `PING`/`PONG` liveness, monotonic timestamp correlation, and EWMA RTT smoothing.
#[derive(Debug, Clone)]
pub struct HeartbeatTracker {
    interval: Duration,
    timeout: Duration,
    session_start: Instant,
    last_ping_sent_at: Option<Instant>,
    last_rx_activity: Instant,
    outstanding_pings: VecDeque<u64>,
    ewma_rtt_ms: Option<f64>,
    last_rtt_ms: Option<u64>,
    min_rtt_ms: Option<u64>,
    pong_count: u64,
}

impl HeartbeatTracker {
    /// Initializes a tracker anchored at monotonic `now`.
    pub fn new(interval: Duration, timeout: Duration, now: Instant) -> Self {
        Self {
            interval,
            timeout,
            session_start: now,
            last_ping_sent_at: None,
            last_rx_activity: now,
            outstanding_pings: VecDeque::with_capacity(MAX_OUTSTANDING_PINGS),
            ewma_rtt_ms: None,
            last_rtt_ms: None,
            min_rtt_ms: None,
            pong_count: 0,
        }
    }

    /// Immediately emits an initial `PING` at session entry (`t = 0`) so baseline RTT is measured
    /// without waiting a full heartbeat interval, arming subsequent interval pacing from `now`.
    pub fn take_initial_ping(&mut self, now: Instant) -> PingPong {
        let ts_us = now.saturating_duration_since(self.session_start).as_micros() as u64;
        self.last_ping_sent_at = Some(now);
        if self.outstanding_pings.len() >= MAX_OUTSTANDING_PINGS {
            self.outstanding_pings.pop_front();
        }
        self.outstanding_pings.push_back(ts_us);
        PingPong {
            is_pong: false,
            timestamp_us: ts_us,
        }
    }

    /// Returns a `PingPong { is_pong: false, timestamp_us }` if `interval` has elapsed.
    pub fn next_ping_if_due(&mut self, now: Instant) -> Option<PingPong> {
        let due = match self.last_ping_sent_at {
            None => now.saturating_duration_since(self.session_start) >= self.interval,
            Some(last) => now.saturating_duration_since(last) >= self.interval,
        };
        if !due {
            return None;
        }
        let ts_us = now.saturating_duration_since(self.session_start).as_micros() as u64;
        self.last_ping_sent_at = Some(now);
        if self.outstanding_pings.len() >= MAX_OUTSTANDING_PINGS {
            self.outstanding_pings.pop_front();
        }
        self.outstanding_pings.push_back(ts_us);
        Some(PingPong {
            is_pong: false,
            timestamp_us: ts_us,
        })
    }

    /// Records incoming `PING` activity and produces the immediate `PONG` reply echoing `timestamp_us`.
    pub fn on_rx_ping(&mut self, ping: PingPong, now: Instant) -> PingPong {
        self.last_rx_activity = now;
        PingPong {
            is_pong: true,
            timestamp_us: ping.timestamp_us,
        }
    }

    /// Validates an incoming `PONG`, updates EWMA RTT if it matches an outstanding `PING`,
    /// and ignores forged/future or unmatched timestamps.
    pub fn on_rx_pong(&mut self, pong: PingPong, now: Instant) -> Option<u64> {
        self.last_rx_activity = now;
        if !pong.is_pong {
            return None;
        }
        let now_us = now.saturating_duration_since(self.session_start).as_micros() as u64;
        if pong.timestamp_us > now_us {
            return None;
        }
        let pos = self
            .outstanding_pings
            .iter()
            .position(|&ts| ts == pong.timestamp_us)?;
        self.outstanding_pings.remove(pos);

        let rtt_us = now_us - pong.timestamp_us;
        let sample_ms_f64 = (rtt_us as f64) / 1000.0;
        let sample_ms_u64 = rtt_us / 1000;

        let ewma = match self.ewma_rtt_ms {
            // Re-seed if the first 1-2 replies after session entry were inflated by cold TCP/TLS
            // handshake queueing and the subsequent reply drops by more than half.
            Some(prev) if self.pong_count <= 2 && sample_ms_f64 < prev * 0.5 => sample_ms_f64,
            Some(prev) => (1.0 - EWMA_ALPHA) * prev + EWMA_ALPHA * sample_ms_f64,
            None => sample_ms_f64,
        };
        self.pong_count = self.pong_count.saturating_add(1);
        self.ewma_rtt_ms = Some(ewma);
        self.last_rtt_ms = Some(sample_ms_u64);
        self.min_rtt_ms = Some(match self.min_rtt_ms {
            Some(prev) => prev.min(sample_ms_u64),
            None => sample_ms_u64,
        });
        Some(sample_ms_u64)
    }

    /// Updates liveness timestamp whenever any authenticated frame is received.
    pub fn on_rx_any(&mut self, now: Instant) {
        self.last_rx_activity = now;
    }

    /// Returns `Some(elapsed_ms)` if no authenticated frame has been received within `timeout`.
    pub fn is_timed_out(&self, now: Instant) -> Option<u64> {
        let elapsed = now.saturating_duration_since(self.last_rx_activity);
        if elapsed >= self.timeout {
            Some(elapsed.as_millis() as u64)
        } else {
            None
        }
    }

    pub fn ewma_rtt_ms(&self) -> f64 {
        self.ewma_rtt_ms.unwrap_or(0.0)
    }

    pub fn last_rtt_ms(&self) -> u64 {
        self.last_rtt_ms.unwrap_or(0)
    }

    pub fn min_rtt_ms(&self) -> u64 {
        self.min_rtt_ms.unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_handshake_rtt_spike_reseeds_on_early_drop_only() {
        let start = Instant::now();
        let mut hb = HeartbeatTracker::new(Duration::from_secs(2), Duration::from_secs(25), start);

        // Reply #1 queued behind a cold 2400 ms handshake.
        let p0 = hb.take_initial_ping(start);
        assert_eq!(
            hb.on_rx_pong(
                PingPong { is_pong: true, timestamp_us: p0.timestamp_us },
                start + Duration::from_millis(2400),
            ),
            Some(2400)
        );
        assert!((hb.ewma_rtt_ms() - 2400.0).abs() < 0.01);

        // Reply #2 drops sharply (< prev * 0.5) -> immediately re-seeds instead of lingering >2 s.
        let p1 = hb.next_ping_if_due(start + Duration::from_secs(2)).unwrap();
        assert_eq!(
            hb.on_rx_pong(
                PingPong { is_pong: true, timestamp_us: p1.timestamp_us },
                start + Duration::from_millis(2320),
            ),
            Some(320)
        );
        assert!((hb.ewma_rtt_ms() - 320.0).abs() < 0.01);

        // Reply #3 mildly lower -> regular EWMA smoothing (0.875 * 320 + 0.125 * 300 = 317.5).
        let p2 = hb.next_ping_if_due(start + Duration::from_secs(4)).unwrap();
        hb.on_rx_pong(
            PingPong { is_pong: true, timestamp_us: p2.timestamp_us },
            start + Duration::from_millis(4300),
        );
        assert!((hb.ewma_rtt_ms() - 317.5).abs() < 0.01);

        // Reply #4 (steady state, pong_count == 3) sharp drop -> smooth EWMA decay preserved.
        let p3 = hb.next_ping_if_due(start + Duration::from_secs(6)).unwrap();
        hb.on_rx_pong(
            PingPong { is_pong: true, timestamp_us: p3.timestamp_us },
            start + Duration::from_millis(6100),
        );
        let expected = 0.875 * 317.5 + 0.125 * 100.0;
        assert!((hb.ewma_rtt_ms() - expected).abs() < 0.01);
    }
}
