use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use rand::Rng;
use tokio::sync::{watch, Semaphore};
use tokio::time::Instant;

use crate::config::{HopConfig, LegConfig, LegSummary, SimNetConfig};
use crate::telemetry::Telemetry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Uplink,
    Downlink,
}

#[derive(Debug, Clone, Copy)]
struct PacerState {
    next_tx_at: Instant,
    last_deliver_at: Instant,
}

impl PacerState {
    fn new(now: Instant) -> Self {
        Self {
            next_tx_at: now,
            last_deliver_at: now,
        }
    }

    fn reset(&mut self, now: Instant) {
        self.next_tx_at = now;
        self.last_deliver_at = now;
    }
}

pub enum TcpSchedule {
    Cut,
    Deliver {
        deliver_at: Instant,
        backpressure: Duration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpDropReason {
    LinkCut,
    UdpBlock,
    Loss,
    QueueFull,
}

pub enum UdpSchedule {
    Drop(UdpDropReason),
    Deliver { deliver_at: Instant },
}

pub struct HopRuntime {
    config: RwLock<HopConfig>,
    uplink: Mutex<PacerState>,
    downlink: Mutex<PacerState>,
    tcp_uplink_flows: Mutex<HashMap<u64, PacerState>>,
    tcp_downlink_flows: Mutex<HashMap<u64, PacerState>>,
}

impl HopRuntime {
    pub fn new(cfg: HopConfig) -> Self {
        let now = Instant::now();
        Self {
            config: RwLock::new(cfg),
            uplink: Mutex::new(PacerState::new(now)),
            downlink: Mutex::new(PacerState::new(now)),
            tcp_uplink_flows: Mutex::new(HashMap::new()),
            tcp_downlink_flows: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> HopConfig {
        self.config.read().unwrap().clone()
    }

    pub fn set_config(&self, cfg: HopConfig) {
        let reset_needed = {
            let mut guard = self.config.write().unwrap();
            let needed = guard.bandwidth_kbps != cfg.bandwidth_kbps || cfg.rtt_ms < guard.rtt_ms;
            *guard = cfg;
            needed
        };
        if reset_needed {
            self.reset_pacers();
        }
    }

    pub fn reset_pacers(&self) {
        let now = Instant::now();
        self.uplink.lock().unwrap().reset(now);
        self.downlink.lock().unwrap().reset(now);
        self.tcp_uplink_flows.lock().unwrap().clear();
        self.tcp_downlink_flows.lock().unwrap().clear();
    }

    pub fn release_tcp_flow(&self, flow_id: u64) {
        self.tcp_uplink_flows.lock().unwrap().remove(&flow_id);
        self.tcp_downlink_flows.lock().unwrap().remove(&flow_id);
    }

    fn pacer(&self, dir: Direction) -> &Mutex<PacerState> {
        match dir {
            Direction::Uplink => &self.uplink,
            Direction::Downlink => &self.downlink,
        }
    }

    fn tcp_flows(&self, dir: Direction) -> &Mutex<HashMap<u64, PacerState>> {
        match dir {
            Direction::Uplink => &self.tcp_uplink_flows,
            Direction::Downlink => &self.tcp_downlink_flows,
        }
    }

    pub fn schedule_tcp(&self, dir: Direction, len: usize, telemetry: &Telemetry) -> TcpSchedule {
        self.schedule_tcp_flow(dir, 0, len, telemetry)
    }

    pub fn schedule_tcp_flow(
        &self,
        dir: Direction,
        flow_id: u64,
        len: usize,
        telemetry: &Telemetry,
    ) -> TcpSchedule {
        let cfg = self.config();
        if cfg.link_cut {
            telemetry.link_cut_drops.fetch_add(1, Ordering::Relaxed);
            return TcpSchedule::Cut;
        }

        let now = Instant::now();
        let mut flows = self.tcp_flows(dir).lock().unwrap();
        let pacer = flows.entry(flow_id).or_insert_with(|| PacerState::new(now));

        let (tx_done, backpressure) = if cfg.bandwidth_kbps > 0 {
            let bps = (cfg.bandwidth_kbps as f64) * 1000.0;
            let ser_secs = (len as f64 * 8.0) / bps;
            let ser_dur = Duration::from_secs_f64(ser_secs);
            let start_tx = pacer.next_tx_at.max(now);
            let queued_dur = start_tx.saturating_duration_since(now);
            let max_queue_dur =
                Duration::from_secs_f64((cfg.max_queue_bytes.max(1500) as f64 * 8.0) / bps);
            let tx_done = start_tx + ser_dur;
            pacer.next_tx_at = tx_done;
            let bp = queued_dur.saturating_sub(max_queue_dur);
            (tx_done, bp)
        } else {
            pacer.next_tx_at = now;
            (now, Duration::ZERO)
        };

        let mut rng = rand::thread_rng();
        let base_ms = cfg.rtt_ms / 2.0;
        let jitter_ms = if cfg.jitter_ms > 0.0 {
            let half = cfg.jitter_ms / 4.0;
            rng.gen_range(-half..=half)
        } else {
            0.0
        };
        let prop_dur = Duration::from_secs_f64(((base_ms + jitter_ms) / 1000.0).max(0.0));

        let stall_dur = if cfg.loss_pct > 0.0 {
            let segments = (len as f64 / 1460.0).max(1.0);
            let p_stall = (1.0 - (1.0 - cfg.loss_pct / 100.0).powf(segments)).clamp(0.0, 1.0);
            if rng.gen_bool(p_stall) {
                telemetry.tcp_loss_stalls.fetch_add(1, Ordering::Relaxed);
                Duration::from_secs_f64(cfg.rtt_ms.max(20.0) / 1000.0)
            } else {
                Duration::ZERO
            }
        } else {
            Duration::ZERO
        };

        let candidate = tx_done + prop_dur + stall_dur;
        let deliver_at = candidate.max(pacer.last_deliver_at);
        pacer.last_deliver_at = deliver_at;

        TcpSchedule::Deliver {
            deliver_at,
            backpressure,
        }
    }

    pub fn schedule_udp(&self, dir: Direction, len: usize, telemetry: &Telemetry) -> UdpSchedule {
        let cfg = self.config();
        if cfg.link_cut {
            telemetry.link_cut_drops.fetch_add(1, Ordering::Relaxed);
            telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
            telemetry
                .bytes_dropped
                .fetch_add(len as u64, Ordering::Relaxed);
            return UdpSchedule::Drop(UdpDropReason::LinkCut);
        }
        if cfg.udp_block {
            telemetry.udp_blocked_drops.fetch_add(1, Ordering::Relaxed);
            telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
            telemetry
                .bytes_dropped
                .fetch_add(len as u64, Ordering::Relaxed);
            return UdpSchedule::Drop(UdpDropReason::UdpBlock);
        }
        let mut rng = rand::thread_rng();
        if cfg.loss_pct > 0.0 && rng.gen_range(0.0..100.0) < cfg.loss_pct {
            telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
            telemetry
                .bytes_dropped
                .fetch_add(len as u64, Ordering::Relaxed);
            return UdpSchedule::Drop(UdpDropReason::Loss);
        }

        let now = Instant::now();
        let mut pacer = self.pacer(dir).lock().unwrap();
        let tx_done = if cfg.bandwidth_kbps > 0 {
            let bps = (cfg.bandwidth_kbps as f64) * 1000.0;
            let ser_dur = Duration::from_secs_f64((len as f64 * 8.0) / bps);
            let start_tx = pacer.next_tx_at.max(now);
            let queued_dur = start_tx.saturating_duration_since(now);
            let max_queue_dur =
                Duration::from_secs_f64((cfg.max_queue_bytes.max(1500) as f64 * 8.0) / bps);
            if queued_dur > max_queue_dur {
                telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
                telemetry
                    .bytes_dropped
                    .fetch_add(len as u64, Ordering::Relaxed);
                return UdpSchedule::Drop(UdpDropReason::QueueFull);
            }
            let done = start_tx + ser_dur;
            pacer.next_tx_at = done;
            done
        } else {
            pacer.next_tx_at = now;
            now
        };

        let base_ms = cfg.rtt_ms / 2.0;
        let jitter_ms = if cfg.jitter_ms > 0.0 {
            let half = cfg.jitter_ms / 4.0;
            rng.gen_range(-half..=half)
        } else {
            0.0
        };
        let prop_dur = Duration::from_secs_f64(((base_ms + jitter_ms) / 1000.0).max(0.0));
        UdpSchedule::Deliver {
            deliver_at: tx_done + prop_dur,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct LegUpdate {
    pub hop: Option<usize>,
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub bandwidth_kbps: Option<u64>,
    pub loss_pct: Option<f64>,
    pub udp_block: Option<bool>,
    pub link_cut: Option<bool>,
}

pub struct LegRuntime {
    pub name: String,
    pub base_config: LegConfig,
    hops: RwLock<Vec<Arc<HopRuntime>>>,
    hops_gen_tx: watch::Sender<u64>,
    cut_tx: watch::Sender<bool>,
    cut_generation: AtomicU64,
    pub udp_inflight: Arc<Semaphore>,
}

impl LegRuntime {
    pub fn new(name: String, cfg: LegConfig) -> Arc<Self> {
        let initial_cut = cfg.hops.iter().any(|h| h.link_cut);
        let (cut_tx, _) = watch::channel(initial_cut);
        let (hops_gen_tx, _) = watch::channel(0u64);
        let hops = cfg
            .hops
            .iter()
            .cloned()
            .map(|h| Arc::new(HopRuntime::new(h)))
            .collect();
        Arc::new(Self {
            name,
            base_config: cfg,
            hops: RwLock::new(hops),
            hops_gen_tx,
            cut_tx,
            cut_generation: AtomicU64::new(0),
            udp_inflight: Arc::new(Semaphore::new(2048)),
        })
    }

    pub fn subscribe_cut(&self) -> watch::Receiver<bool> {
        self.cut_tx.subscribe()
    }

    pub fn subscribe_hops_generation(&self) -> watch::Receiver<u64> {
        self.hops_gen_tx.subscribe()
    }

    pub fn is_cut(&self) -> bool {
        *self.cut_tx.borrow()
    }

    pub fn hops_snapshot(&self) -> Vec<Arc<HopRuntime>> {
        self.hops.read().unwrap().clone()
    }

    pub fn release_tcp_flow(&self, flow_id: u64) {
        for hop in self.hops.read().unwrap().iter() {
            hop.release_tcp_flow(flow_id);
        }
    }

    pub fn summary(&self) -> LegSummary {
        let hops: Vec<HopConfig> = self.hops.read().unwrap().iter().map(|h| h.config()).collect();
        let cfg = LegConfig {
            tcp_listen: self.base_config.tcp_listen,
            tcp_upstream: self.base_config.tcp_upstream,
            udp_listen: self.base_config.udp_listen,
            udp_upstream: self.base_config.udp_upstream,
            hops,
        };
        cfg.summary()
    }

    pub fn replace_hops(&self, new_hops: Vec<HopConfig>) -> Result<()> {
        if new_hops.is_empty() {
            anyhow::bail!("hops must not be empty");
        }
        for h in &new_hops {
            h.validate()?;
        }
        let cut_now = new_hops.iter().any(|h| h.link_cut);
        let topology_changed = {
            let mut hops_guard = self.hops.write().unwrap();
            if hops_guard.len() == new_hops.len() {
                for (rt, cfg) in hops_guard.iter().zip(new_hops) {
                    rt.set_config(cfg);
                    rt.reset_pacers();
                }
                false
            } else {
                let runtimes = new_hops
                    .into_iter()
                    .map(|h| Arc::new(HopRuntime::new(h)))
                    .collect();
                *hops_guard = runtimes;
                true
            }
        };
        if topology_changed {
            self.hops_gen_tx.send_modify(|g| *g = g.wrapping_add(1));
        }
        self.cut_generation.fetch_add(1, Ordering::Relaxed);
        self.cut_tx.send_replace(cut_now);
        Ok(())
    }

    pub fn apply_update(&self, upd: &LegUpdate) -> Result<LegSummary> {
        let hops_guard = self.hops.read().unwrap();
        let mut updated_configs: Vec<HopConfig> = hops_guard.iter().map(|h| h.config()).collect();

        if let Some(idx) = upd.hop {
            let target = updated_configs
                .get_mut(idx)
                .with_context(|| format!("hop index {idx} out of range"))?;
            if let Some(v) = upd.rtt_ms {
                target.rtt_ms = v;
            }
            if let Some(v) = upd.jitter_ms {
                target.jitter_ms = v;
            }
            if let Some(v) = upd.bandwidth_kbps {
                target.bandwidth_kbps = v;
            }
            if let Some(v) = upd.loss_pct {
                target.loss_pct = v;
            }
            if let Some(v) = upd.udp_block {
                target.udp_block = v;
            }
            if let Some(v) = upd.link_cut {
                target.link_cut = v;
            }
        } else {
            for (idx, h) in updated_configs.iter_mut().enumerate() {
                if let Some(v) = upd.rtt_ms {
                    h.rtt_ms = if idx == 0 { v } else { 0.0 };
                }
                if let Some(v) = upd.jitter_ms {
                    h.jitter_ms = if idx == 0 { v } else { 0.0 };
                }
                if let Some(v) = upd.bandwidth_kbps {
                    h.bandwidth_kbps = if idx == 0 { v } else { 0 };
                }
                if let Some(v) = upd.loss_pct {
                    h.loss_pct = if idx == 0 { v } else { 0.0 };
                }
                if let Some(v) = upd.udp_block {
                    h.udp_block = if v { idx == 0 } else { false };
                }
                if let Some(v) = upd.link_cut {
                    h.link_cut = if v { idx == 0 } else { false };
                }
            }
        }

        for h in &updated_configs {
            h.validate()?;
        }
        for (rt, cfg) in hops_guard.iter().zip(updated_configs) {
            rt.set_config(cfg);
        }
        drop(hops_guard);

        let cut_now = self.hops.read().unwrap().iter().any(|h| h.config().link_cut);
        if upd.link_cut.is_some() {
            self.cut_generation.fetch_add(1, Ordering::Relaxed);
        }
        self.cut_tx.send_replace(cut_now);
        Ok(self.summary())
    }

    pub fn set_cut(&self, cut: bool) -> u64 {
        let hops = self.hops.read().unwrap();
        for (idx, rt) in hops.iter().enumerate() {
            let mut cfg = rt.config();
            cfg.link_cut = if cut { idx == 0 } else { false };
            rt.set_config(cfg);
        }
        let gen_id = self.cut_generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.cut_tx.send_replace(cut);
        gen_id
    }

    pub fn current_cut_generation(&self) -> u64 {
        self.cut_generation.load(Ordering::Relaxed)
    }
}

pub struct SimNetState {
    pub initial_config: SimNetConfig,
    pub legs: BTreeMap<String, Arc<LegRuntime>>,
    pub telemetry: Arc<Telemetry>,
}

impl SimNetState {
    pub fn new(cfg: SimNetConfig) -> Arc<Self> {
        let mut legs = BTreeMap::new();
        for (name, leg_cfg) in &cfg.legs {
            legs.insert(name.clone(), LegRuntime::new(name.clone(), leg_cfg.clone()));
        }
        Arc::new(Self {
            initial_config: cfg,
            legs,
            telemetry: Arc::new(Telemetry::default()),
        })
    }

    pub fn apply_preset(&self, preset: &str) -> Result<()> {
        let mut scratch = self.initial_config.clone();
        scratch.apply_preset(preset)?;
        for (name, leg_cfg) in scratch.legs {
            if let Some(rt) = self.legs.get(&name) {
                rt.replace_hops(leg_cfg.hops)?;
            }
        }
        Ok(())
    }

    /// Restores all legs to their startup `initial_config` (updates existing hops in-place
    /// or rebuilds active pipelines on hop-count changes) and resets telemetry counters.
    pub fn reset_all(&self) -> Result<()> {
        for (name, leg_cfg) in &self.initial_config.legs {
            if let Some(rt) = self.legs.get(name) {
                rt.replace_hops(leg_cfg.hops.clone())?;
            }
        }
        self.telemetry.reset();
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[tokio::test]
    async fn tcp_fifo_ordering_under_jitter() {
        let hop = HopRuntime::new(HopConfig {
            name: "jitter".into(),
            rtt_ms: 40.0,
            jitter_ms: 20.0,
            bandwidth_kbps: 10_000,
            loss_pct: 0.0,
            udp_block: false,
            link_cut: false,
            max_queue_bytes: 64 * 1024,
        });
        let tel = Telemetry::default();
        let mut prev = Instant::now();
        for _ in 0..50 {
            match hop.schedule_tcp(Direction::Uplink, 1400, &tel) {
                TcpSchedule::Deliver { deliver_at, .. } => {
                    assert!(deliver_at >= prev, "TCP deliver_at must be monotonic FIFO");
                    prev = deliver_at;
                }
                TcpSchedule::Cut => panic!("unexpected cut"),
            }
        }
    }

    #[tokio::test]
    async fn udp_bounded_queue_tail_drop_and_block() {
        let hop = HopRuntime::new(HopConfig {
            name: "tight-q".into(),
            rtt_ms: 10.0,
            jitter_ms: 0.0,
            bandwidth_kbps: 100, // 12.5 KB/s
            loss_pct: 0.0,
            udp_block: false,
            link_cut: false,
            max_queue_bytes: 3000, // ~240ms max queue
        });
        let tel = Telemetry::default();
        let mut dropped = 0usize;
        for _ in 0..10 {
            if matches!(
                hop.schedule_udp(Direction::Uplink, 1500, &tel),
                UdpSchedule::Drop(UdpDropReason::QueueFull)
            ) {
                dropped += 1;
            }
        }
        assert!(dropped > 0, "expected tail-drop when UDP queue fills");

        hop.set_config(HopConfig {
            udp_block: true,
            ..hop.config()
        });
        assert!(matches!(
            hop.schedule_udp(Direction::Downlink, 100, &tel),
            UdpSchedule::Drop(UdpDropReason::UdpBlock)
        ));
    }

    #[test]
    fn leg_runtime_multi_hop_update_syncs_summary() {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let addr = SocketAddr::new(lo, 10000);
        let leg = LegRuntime::new(
            "leg_b".into(),
            LegConfig {
                tcp_listen: addr,
                tcp_upstream: addr,
                udp_listen: addr,
                udp_upstream: addr,
                hops: vec![
                    HopConfig {
                        name: "h1".into(),
                        rtt_ms: 90.0,
                        jitter_ms: 12.0,
                        bandwidth_kbps: 8000,
                        loss_pct: 0.6,
                        ..HopConfig::default()
                    },
                    HopConfig {
                        name: "h2".into(),
                        rtt_ms: 40.0,
                        jitter_ms: 8.0,
                        bandwidth_kbps: 8000,
                        loss_pct: 0.4,
                        ..HopConfig::default()
                    },
                ],
            },
        );
        assert_eq!(leg.summary().rtt_ms, 130.0);
        let updated = leg
            .apply_update(&LegUpdate {
                rtt_ms: Some(15.0),
                ..LegUpdate::default()
            })
            .unwrap();
        assert_eq!(updated.rtt_ms, 15.0);
    }

    #[tokio::test]
    async fn tcp_per_flow_pacing_isolates_sparse_flow_from_bulk_flow() {
        let hop = HopRuntime::new(HopConfig {
            name: "fq-iso".into(),
            rtt_ms: 0.0,
            jitter_ms: 0.0,
            bandwidth_kbps: 2000,
            loss_pct: 0.0,
            udp_block: false,
            link_cut: false,
            max_queue_bytes: 256 * 1024,
        });
        let tel = Telemetry::default();
        let t0 = Instant::now();
        let mut last_bulk_deliver = t0;
        for _ in 0..12 {
            match hop.schedule_tcp_flow(Direction::Uplink, 101, 32 * 1024, &tel) {
                TcpSchedule::Deliver { deliver_at, .. } => {
                    last_bulk_deliver = deliver_at;
                }
                TcpSchedule::Cut => panic!("unexpected cut"),
            }
        }
        assert!(
            last_bulk_deliver.saturating_duration_since(t0) >= Duration::from_millis(1200),
            "bulk flow must remain bandwidth-capped at 2000 kbps"
        );

        let sparse_deliver = match hop.schedule_tcp_flow(Direction::Uplink, 202, 64, &tel) {
            TcpSchedule::Deliver {
                deliver_at,
                backpressure,
            } => {
                assert_eq!(backpressure, Duration::ZERO);
                deliver_at
            }
            TcpSchedule::Cut => panic!("unexpected cut"),
        };
        assert!(
            sparse_deliver.saturating_duration_since(t0) < Duration::from_millis(50),
            "sparse flow must not be HOL-blocked by concurrent bulk flow"
        );
    }
}
