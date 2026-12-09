use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

#[derive(Default)]
pub struct Telemetry {
    pub packets_forwarded: AtomicU64,
    pub packets_dropped: AtomicU64,
    pub bytes_forwarded: AtomicU64,
    pub bytes_dropped: AtomicU64,
    pub udp_blocked_drops: AtomicU64,
    pub udp_blocked_probes: AtomicU64,
    pub link_cut_drops: AtomicU64,
    pub link_cuts: AtomicU64,
    pub tcp_loss_stalls: AtomicU64,
    pub active_tcp_conns: AtomicU64,
    pub udp_reordered_packets: AtomicU64,
    pub spike_events: AtomicU64,
    pub cold_handshake_stalls_injected: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetrySnapshot {
    pub packets_forwarded: u64,
    pub packets_dropped: u64,
    pub bytes_forwarded: u64,
    pub bytes_dropped: u64,
    pub udp_blocked_drops: u64,
    pub udp_blocked_probes: u64,
    pub link_cut_drops: u64,
    pub link_cuts: u64,
    pub tcp_loss_stalls: u64,
    pub active_tcp_conns: u64,
    pub udp_reordered_packets: u64,
    pub spike_events: u64,
    pub cold_handshake_stalls_injected: u64,
}

impl Telemetry {
    pub fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            packets_forwarded: self.packets_forwarded.load(Ordering::Relaxed),
            packets_dropped: self.packets_dropped.load(Ordering::Relaxed),
            bytes_forwarded: self.bytes_forwarded.load(Ordering::Relaxed),
            bytes_dropped: self.bytes_dropped.load(Ordering::Relaxed),
            udp_blocked_drops: self.udp_blocked_drops.load(Ordering::Relaxed),
            udp_blocked_probes: self.udp_blocked_probes.load(Ordering::Relaxed),
            link_cut_drops: self.link_cut_drops.load(Ordering::Relaxed),
            link_cuts: self.link_cuts.load(Ordering::Relaxed),
            tcp_loss_stalls: self.tcp_loss_stalls.load(Ordering::Relaxed),
            active_tcp_conns: self.active_tcp_conns.load(Ordering::Relaxed),
            udp_reordered_packets: self.udp_reordered_packets.load(Ordering::Relaxed),
            spike_events: self.spike_events.load(Ordering::Relaxed),
            cold_handshake_stalls_injected: self
                .cold_handshake_stalls_injected
                .load(Ordering::Relaxed),
        }
    }

    pub fn reset(&self) {
        self.packets_forwarded.store(0, Ordering::Relaxed);
        self.packets_dropped.store(0, Ordering::Relaxed);
        self.bytes_forwarded.store(0, Ordering::Relaxed);
        self.bytes_dropped.store(0, Ordering::Relaxed);
        self.udp_blocked_drops.store(0, Ordering::Relaxed);
        self.udp_blocked_probes.store(0, Ordering::Relaxed);
        self.link_cut_drops.store(0, Ordering::Relaxed);
        self.link_cuts.store(0, Ordering::Relaxed);
        self.tcp_loss_stalls.store(0, Ordering::Relaxed);
        self.udp_reordered_packets.store(0, Ordering::Relaxed);
        self.spike_events.store(0, Ordering::Relaxed);
        self.cold_handshake_stalls_injected
            .store(0, Ordering::Relaxed);
    }
}
