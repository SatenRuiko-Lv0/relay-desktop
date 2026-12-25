use std::collections::VecDeque;

use crate::error::ProtoError;
use crate::frame::{MAX_BITRATE_KBPS, MIN_BITRATE_KBPS};

/// 3-tier congestion state for active frame-dropping flow control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlowTier {
    Green,
    Yellow,
    Red,
}

/// Tunable configuration for [`FlowController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub yellow_cut_cooldown_ms: u64,
    pub green_ramp_cooldown_ms: u64,
    pub drain_timeout_ms: u64,
}

impl Default for FlowConfig {
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 2_500,
            max_bitrate_kbps: 30_000,
            initial_bitrate_kbps: 12_000,
            yellow_cut_cooldown_ms: 800,
            green_ramp_cooldown_ms: 600,
            drain_timeout_ms: 1_500,
        }
    }
}

impl FlowConfig {
    /// Validates bitrate bounds (`100 <= min <= max <= 200_000`).
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.min_bitrate_kbps < MIN_BITRATE_KBPS {
            return Err(ProtoError::InvalidFlowConfig(format!(
                "min_bitrate_kbps {} must be >= {MIN_BITRATE_KBPS}",
                self.min_bitrate_kbps
            )));
        }
        if self.min_bitrate_kbps > self.max_bitrate_kbps {
            return Err(ProtoError::InvalidFlowConfig(format!(
                "min_bitrate_kbps {} > max_bitrate_kbps {}",
                self.min_bitrate_kbps, self.max_bitrate_kbps
            )));
        }
        if self.max_bitrate_kbps > MAX_BITRATE_KBPS {
            return Err(ProtoError::InvalidFlowConfig(format!(
                "max_bitrate_kbps {} must be <= {MAX_BITRATE_KBPS}",
                self.max_bitrate_kbps
            )));
        }
        Ok(())
    }
}

/// Per-tick telemetry input fed into [`FlowController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowInput {
    pub in_flight_frames: u32,
    pub send_stall_ms: u64,
    pub rtt_ms: u64,
    pub now_ms: u64,
}

/// Output decision returned by [`FlowController::on_tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowDecision {
    pub tier: FlowTier,
    pub target_bitrate_kbps: u32,
    pub should_skip_pframe: bool,
    pub force_idr: bool,
    pub bitrate_changed: bool,
}

/// Deterministic 3-tier (`Green`/`Yellow`/`Red`) flow controller with `[15ms, 20ms)` hold deadband,
/// step cooldowns, active P-frame dropping, and bounded drain-to-IDR recovery.
#[derive(Debug, Clone)]
pub struct FlowController {
    config: FlowConfig,
    tier: FlowTier,
    target_bitrate_kbps: u32,
    drain_started_ms: Option<u64>,
    last_yellow_cut_ms: Option<u64>,
    last_green_ramp_ms: Option<u64>,
}

impl FlowController {
    /// Creates a new [`FlowController`] after validating `config`.
    pub fn new(config: FlowConfig) -> Result<Self, ProtoError> {
        config.validate()?;
        let initial = config
            .initial_bitrate_kbps
            .clamp(config.min_bitrate_kbps, config.max_bitrate_kbps);
        Ok(Self {
            config,
            tier: FlowTier::Green,
            target_bitrate_kbps: initial,
            drain_started_ms: None,
            last_yellow_cut_ms: None,
            last_green_ramp_ms: None,
        })
    }

    /// Returns the current flow tier.
    pub const fn tier(&self) -> FlowTier {
        self.tier
    }

    /// Returns the current target encoder bitrate in kbps.
    pub const fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps
    }

    /// Returns the active configuration.
    pub const fn config(&self) -> &FlowConfig {
        &self.config
    }

    /// Updates dynamic bitrate bounds (e.g., from `QUALITY_CONFIG`), clamping current target bitrate.
    pub fn set_bitrate_bounds(&mut self, min_kbps: u32, max_kbps: u32) -> Result<(), ProtoError> {
        let mut next_cfg = self.config;
        next_cfg.min_bitrate_kbps = min_kbps;
        next_cfg.max_bitrate_kbps = max_kbps;
        next_cfg.validate()?;
        self.config = next_cfg;
        self.target_bitrate_kbps = self.target_bitrate_kbps.clamp(min_kbps, max_kbps);
        Ok(())
    }

    /// Sets the active target bitrate immediately (clamped to configured `[min, max]` bounds),
    /// used when upgrading to a fast LAN Direct link or applying an explicit user quality preset.
    pub fn set_target_bitrate_kbps(&mut self, kbps: u32) {
        self.target_bitrate_kbps =
            kbps.clamp(self.config.min_bitrate_kbps, self.config.max_bitrate_kbps);
    }

    /// Evaluates one telemetry tick and returns the deterministic [`FlowDecision`].
    pub fn on_tick(&mut self, input: FlowInput) -> FlowDecision {
        let prev_bitrate = self.target_bitrate_kbps;
        // BDP-aware in-flight allowance so high-refresh (60fps) Wi-Fi bursts and cross-region
        // VPS relay links never trip false-positive Red collapses.
        let bdp_extra = if input.rtt_ms > 80 {
            ((input.rtt_ms - 80) / 25).min(24) as u32
        } else {
            0
        };
        let drain_in_flight = 4u32.saturating_add(bdp_extra);
        let yellow_in_flight = 6u32.saturating_add(bdp_extra);
        let red_in_flight = 14u32.saturating_add(bdp_extra.saturating_mul(2));

        if self.tier == FlowTier::Red {
            let drain_start = self.drain_started_ms.unwrap_or(input.now_ms);
            let drained = input.in_flight_frames <= drain_in_flight && input.send_stall_ms < 120;
            let timed_out =
                input.now_ms.saturating_sub(drain_start) >= self.config.drain_timeout_ms;

            if !drained && !timed_out {
                return FlowDecision {
                    tier: FlowTier::Red,
                    target_bitrate_kbps: self.target_bitrate_kbps,
                    should_skip_pframe: true,
                    force_idr: false,
                    bitrate_changed: false,
                };
            }

            self.tier = FlowTier::Yellow;
            self.drain_started_ms = None;
            self.last_yellow_cut_ms = Some(input.now_ms);
            self.last_green_ramp_ms = Some(input.now_ms);
            return FlowDecision {
                tier: FlowTier::Yellow,
                target_bitrate_kbps: self.target_bitrate_kbps,
                should_skip_pframe: false,
                force_idr: true,
                bitrate_changed: self.target_bitrate_kbps != prev_bitrate,
            };
        }

        // Rule 1: Red (proportional -50% cut instead of instant cliff to min_bitrate_kbps)
        if input.in_flight_frames >= red_in_flight || input.send_stall_ms >= 120 {
            self.tier = FlowTier::Red;
            self.drain_started_ms = Some(input.now_ms);
            let cut = ((self.target_bitrate_kbps as u64 * 50) / 100)
                .max(self.config.min_bitrate_kbps as u64) as u32;
            self.target_bitrate_kbps = cut;
            self.last_green_ramp_ms = Some(input.now_ms);
            return FlowDecision {
                tier: FlowTier::Red,
                target_bitrate_kbps: self.target_bitrate_kbps,
                should_skip_pframe: true,
                force_idr: false,
                bitrate_changed: self.target_bitrate_kbps != prev_bitrate,
            };
        }

        // Rule 2: Yellow (mild congestion, -25% step with cooldown)
        if input.in_flight_frames >= yellow_in_flight || input.send_stall_ms >= 30 {
            self.tier = FlowTier::Yellow;
            let can_cut = self
                .last_yellow_cut_ms
                .is_none_or(|t| input.now_ms.saturating_sub(t) >= self.config.yellow_cut_cooldown_ms);
            if can_cut {
                let cut = ((self.target_bitrate_kbps as u64 * 75) / 100)
                    .max(self.config.min_bitrate_kbps as u64) as u32;
                self.target_bitrate_kbps = cut;
                self.last_yellow_cut_ms = Some(input.now_ms);
                self.last_green_ramp_ms = Some(input.now_ms);
            }
            return FlowDecision {
                tier: FlowTier::Yellow,
                target_bitrate_kbps: self.target_bitrate_kbps,
                should_skip_pframe: false,
                force_idr: false,
                bitrate_changed: self.target_bitrate_kbps != prev_bitrate,
            };
        }

        // Rule 3: Hold / Deadband ([20ms, 30ms) stall with in_flight < yellow_in_flight)
        if input.send_stall_ms >= 20 {
            return FlowDecision {
                tier: self.tier,
                target_bitrate_kbps: self.target_bitrate_kbps,
                should_skip_pframe: false,
                force_idr: false,
                bitrate_changed: false,
            };
        }

        // Rule 4: Green (smooth, +15% ramp with cooldown so links recover crisply in seconds)
        self.tier = FlowTier::Green;
        match self.last_green_ramp_ms {
            None => {
                self.last_green_ramp_ms = Some(input.now_ms);
            }
            Some(last) => {
                if input.now_ms.saturating_sub(last) >= self.config.green_ramp_cooldown_ms {
                    if self.target_bitrate_kbps < self.config.max_bitrate_kbps {
                        let next = ((self.target_bitrate_kbps as u64 * 115) / 100)
                            .max(self.target_bitrate_kbps as u64 + 1)
                            .min(self.config.max_bitrate_kbps as u64)
                            as u32;
                        self.target_bitrate_kbps = next;
                    }
                    self.last_green_ramp_ms = Some(input.now_ms);
                }
            }
        }

        FlowDecision {
            tier: FlowTier::Green,
            target_bitrate_kbps: self.target_bitrate_kbps,
            should_skip_pframe: false,
            force_idr: false,
            bitrate_changed: self.target_bitrate_kbps != prev_bitrate,
        }
    }
}

/// Rolling split-window minimum RTT baseline tracker (20 non-stalled samples).
///
/// Tracks decreases downward immediately, freezes the baseline while the recent half exceeds the
/// older half by more than `10 ms` (preventing standing queues from being absorbed as baseline),
/// and otherwise nudges upward smoothly (`clamp(rise / 2, 1, 50) ms`) to follow genuine route shifts.
#[derive(Debug, Clone, Default)]
pub struct RttBaselineTracker {
    samples: VecDeque<u64>,
    baseline_ms: Option<u64>,
}

impl RttBaselineTracker {
    pub const WINDOW_LEN: usize = 20;
    const RISE_FREEZE_MARGIN_MS: u64 = 10;
    const MAX_UPWARD_STEP_MS: u64 = 50;

    pub const fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            baseline_ms: None,
        }
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.baseline_ms = None;
    }

    pub const fn baseline_ms(&self) -> Option<u64> {
        self.baseline_ms
    }

    /// Records a monotonic RTT measurement (`ms`) and returns the active baseline (`ms`).
    pub fn record(&mut self, rtt_ms: u64, is_stalled: bool) -> u64 {
        if rtt_ms == 0 {
            return self.baseline_ms.unwrap_or(0);
        }
        if !is_stalled {
            if self.samples.len() >= Self::WINDOW_LEN {
                self.samples.pop_front();
            }
            self.samples.push_back(rtt_ms);
        }
        let Some(window_min) = self.samples.iter().copied().min() else {
            self.baseline_ms = Some(rtt_ms);
            return rtt_ms;
        };
        let next = match self.baseline_ms {
            None => window_min,
            Some(prev) if window_min < prev => window_min,
            Some(prev)
                if !is_stalled && window_min > prev && self.samples.len() >= Self::WINDOW_LEN / 2 =>
            {
                let mid = self.samples.len() / 2;
                let older_min = self.samples.iter().take(mid).copied().min().unwrap_or(prev);
                let recent_min = self.samples.iter().skip(mid).copied().min().unwrap_or(prev);
                if recent_min <= older_min.saturating_add(Self::RISE_FREEZE_MARGIN_MS) {
                    let rise = window_min.saturating_sub(prev);
                    prev.saturating_add((rise / 2).clamp(1, Self::MAX_UPWARD_STEP_MS))
                } else {
                    prev
                }
            }
            Some(prev) => prev,
        };
        self.baseline_ms = Some(next);
        next
    }

    pub fn excess_ms(&self, rtt_ms: u64) -> u64 {
        match self.baseline_ms {
            Some(base) if rtt_ms > 0 => rtt_ms.saturating_sub(base),
            _ => 0,
        }
    }
}

/// Configuration for [`ExcessDelayQos`] over reliable streams (Raw TCP / WSS / QUIC stream).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcessDelayQosConfig {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub initial_bitrate_kbps: u32,
    pub ceiling_fps: u8,
    pub startup_fps: u8,
    pub is_lan_direct: bool,
}

impl ExcessDelayQosConfig {
    pub fn wan_default(ceiling_fps: u8) -> Self {
        let cap = ceiling_fps.max(ExcessDelayQos::MIN_AUTO_FPS);
        Self {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 16_000,
            initial_bitrate_kbps: 4_000,
            ceiling_fps: cap,
            startup_fps: ExcessDelayQos::WAN_STARTUP_FPS.min(cap),
            is_lan_direct: false,
        }
    }

    pub fn p2p_wan_default(ceiling_fps: u8) -> Self {
        let cap = ceiling_fps.clamp(15, 120);
        Self {
            min_bitrate_kbps: 1_500,
            max_bitrate_kbps: 24_000,
            initial_bitrate_kbps: 6_000,
            ceiling_fps: cap,
            startup_fps: ExcessDelayQos::WAN_STARTUP_FPS.min(cap),
            is_lan_direct: false,
        }
    }

    pub fn lan_default(ceiling_fps: u8) -> Self {
        let cap = ceiling_fps.max(ExcessDelayQos::MIN_AUTO_FPS);
        Self {
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 35_000,
            initial_bitrate_kbps: 16_000,
            ceiling_fps: cap,
            startup_fps: cap,
            is_lan_direct: true,
        }
    }
}

/// Snapshot output produced by [`ExcessDelayQos`].
///
/// Over reliable ordered transports, congestion backoff adapts bitrate and pre-encode FPS
/// smoothly and **never** drops mid-GOP P-frames or forces congestion-induced IDR keyframes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcessDelayDecision {
    pub tier: FlowTier,
    pub target_bitrate_kbps: u32,
    pub target_fps: u8,
    pub baseline_rtt_ms: u64,
    pub excess_rtt_ms: u64,
    pub bitrate_changed: bool,
    pub evaluated: bool,
}

/// Reliable-stream congestion controller driven by baseline-subtracted excess delay.
///
/// Key properties (clean-room synthesis):
/// - Evaluates RTT samples at most once per `max(1000 ms, baseline_rtt_ms)` so high-rate ACKs
///   cannot exhaust spike tolerance inside a single transient jitter burst.
/// - Resets bad streaks immediately on any single reply with `excess_rtt_ms < 150 ms`, tolerating
///   periodic isolated proxy latency spikes (e.g. 1-in-4 `~485 ms` jumps) without backing off.
/// - Cuts bitrate first (`>= 2` consecutive bad replies per `3 s` window) and defers FPS drops
///   until bitrate headroom is spent or bad replies persist (`-20%`, or `-50%` when severe).
/// - Starts WAN sessions gently at `15 fps` / `~1.5 Mbps`, doubling FPS after `2` consecutive
///   clean replies with `excess_rtt_ms < 50 ms`, and ramps bitrate every `3 s` only while dynamic
///   frames are actually flowing.
/// - Tracks sustained client decoder queue depth (`> 4` for `>= 1 s`) strictly as a separate
///   FPS-only ceiling without cutting bitrate or triggering IDRs.
#[derive(Debug, Clone)]
pub struct ExcessDelayQos {
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    target_bitrate_kbps: u32,
    ceiling_fps: u8,
    network_fps: u8,
    decoder_fps_cap: Option<u8>,
    high_depth_since_ms: Option<u64>,
    last_depth_adjust_ms: Option<u64>,
    baseline: RttBaselineTracker,
    eval_window_min_rtt_ms: Option<u64>,
    last_rtt_ms: u64,
    last_excess_ms: u64,
    last_eval_ms: Option<u64>,
    last_bitrate_adjust_ms: Option<u64>,
    last_bitrate_cut_ms: Option<u64>,
    last_stall_check_ms: Option<u64>,
    startup_ramping: bool,
    bitrate_startup_ramping: bool,
    startup_clean_streak: u8,
    consecutive_bad: u8,
    fps_bad_streak: u8,
    cut_bitrate_this_episode: bool,
    stall_ticks: u8,
    stall_reference_fps: Option<u8>,
    fps_before_congestion: Option<u8>,
    good_restore_streak: u8,
    restore_guard_remaining: u8,
    excess_sum_window: u64,
    excess_count_window: u32,
    dynamic_frames_since_adjust: u32,
    is_lan_direct: bool,
    tier: FlowTier,
}

impl ExcessDelayQos {
    pub const MIN_AUTO_FPS: u8 = 5;
    pub const MIN_DECODER_CAP_FPS: u8 = 10;
    pub const WAN_STARTUP_FPS: u8 = 30;
    pub const EXCESS_STARTUP_FAST_MS: u64 = 50;
    pub const EXCESS_YELLOW_DISPLAY_MS: u64 = 60;
    pub const EXCESS_CONGESTION_MS: u64 = 150;
    pub const EXCESS_SEVERE_MS: u64 = 1_000;
    pub const MIN_EVAL_INTERVAL_MS: u64 = 1_000;
    pub const STARTUP_ADJUST_INTERVAL_MS: u64 = 1_500;
    pub const ADJUST_BITRATE_INTERVAL_MS: u64 = 3_000;
    pub const PROBE_STALL_BRAKE_MS: u64 = 2_000;
    pub const RESTORE_GUARD_SAMPLES: u8 = 5;
    pub const STARTUP_MIN_FRAMES: u32 = 2;
    pub const DYNAMIC_SCREEN_MIN_FRAMES: u32 = 6;
    pub const DECODER_HIGH_DEPTH: u16 = 4;
    pub const DECODER_LOW_DEPTH: u16 = 2;
    pub const REBASELINE_AFTER_CONGESTED_EVALS: u8 = 12;

    pub fn new(cfg: ExcessDelayQosConfig) -> Self {
        let min_br = cfg.min_bitrate_kbps.max(MIN_BITRATE_KBPS);
        let max_br = cfg.max_bitrate_kbps.clamp(min_br, MAX_BITRATE_KBPS);
        let init_br = cfg.initial_bitrate_kbps.clamp(min_br, max_br);
        let ceiling = cfg.ceiling_fps.max(Self::MIN_AUTO_FPS);
        let startup = cfg.startup_fps.clamp(Self::MIN_AUTO_FPS, ceiling);
        Self {
            min_bitrate_kbps: min_br,
            max_bitrate_kbps: max_br,
            target_bitrate_kbps: init_br,
            ceiling_fps: ceiling,
            network_fps: startup,
            decoder_fps_cap: None,
            high_depth_since_ms: None,
            last_depth_adjust_ms: None,
            baseline: RttBaselineTracker::new(),
            eval_window_min_rtt_ms: None,
            last_rtt_ms: 0,
            last_excess_ms: 0,
            last_eval_ms: None,
            last_bitrate_adjust_ms: None,
            last_bitrate_cut_ms: None,
            last_stall_check_ms: None,
            startup_ramping: !cfg.is_lan_direct && startup < ceiling,
            bitrate_startup_ramping: !cfg.is_lan_direct && init_br < max_br,
            startup_clean_streak: 0,
            consecutive_bad: 0,
            fps_bad_streak: 0,
            cut_bitrate_this_episode: false,
            stall_ticks: 0,
            stall_reference_fps: None,
            fps_before_congestion: None,
            good_restore_streak: 0,
            restore_guard_remaining: 0,
            excess_sum_window: 0,
            excess_count_window: 0,
            dynamic_frames_since_adjust: 0,
            is_lan_direct: cfg.is_lan_direct,
            tier: FlowTier::Green,
        }
    }

    pub fn set_bitrate_bounds(&mut self, min_kbps: u32, max_kbps: u32) -> Result<(), ProtoError> {
        let check = FlowConfig {
            min_bitrate_kbps: min_kbps,
            max_bitrate_kbps: max_kbps,
            initial_bitrate_kbps: min_kbps,
            ..FlowConfig::default()
        };
        check.validate()?;
        self.min_bitrate_kbps = min_kbps;
        self.max_bitrate_kbps = max_kbps;
        self.target_bitrate_kbps = self.target_bitrate_kbps.clamp(min_kbps, max_kbps);
        Ok(())
    }

    pub fn set_target_bitrate_kbps(&mut self, kbps: u32) {
        self.target_bitrate_kbps = kbps.clamp(self.min_bitrate_kbps, self.max_bitrate_kbps);
    }

    pub fn set_ceiling_fps(&mut self, ceiling_fps: u8, immediate_lift: bool) {
        let cap = ceiling_fps.max(Self::MIN_AUTO_FPS);
        let prev = self.ceiling_fps;
        self.ceiling_fps = cap;
        if immediate_lift || (cap > prev && !self.startup_ramping && self.fps_before_congestion.is_none() && self.stall_ticks == 0 && self.consecutive_bad == 0) {
            self.network_fps = cap;
            self.startup_ramping = false;
        } else {
            self.network_fps = self.network_fps.min(cap);
        }
        if let Some(dec_cap) = self.decoder_fps_cap {
            if dec_cap >= cap {
                self.decoder_fps_cap = None;
            }
        }
    }

    pub fn record_dynamic_frame(&mut self) {
        self.dynamic_frames_since_adjust = self.dynamic_frames_since_adjust.saturating_add(1);
    }

    /// Clears the RTT baseline tracker, intra-window minimum RTT, and transient congestion/stall
    /// streaks so a transport path switch (e.g. 2ms LAN Direct -> 160ms WAN Relay) immediately
    /// seeds its new baseline instead of misclassifying healthy WAN RTT as standing congestion.
    pub fn reset_baseline(&mut self) {
        self.baseline.reset();
        self.eval_window_min_rtt_ms = None;
        self.last_rtt_ms = 0;
        self.last_excess_ms = 0;
        self.last_eval_ms = None;
        self.last_bitrate_cut_ms = None;
        self.consecutive_bad = 0;
        self.fps_bad_streak = 0;
        self.cut_bitrate_this_episode = false;
        self.stall_ticks = 0;
        self.stall_reference_fps = None;
        self.last_stall_check_ms = None;
        self.fps_before_congestion = None;
        self.good_restore_streak = 0;
        self.restore_guard_remaining = 0;
        self.excess_sum_window = 0;
        self.excess_count_window = 0;
        self.tier = FlowTier::Green;
    }

    /// Clears transient congestion and stall backoff streaks upon a deliberate media pipeline
    /// reconfigure (resolution/FPS/codec/monitor/quality switch) while preserving the learned
    /// path `baseline_rtt_ms` so healthy LAN/WAN links never suffer false-positive FPS/bitrate
    /// collapse from a one-time ~150-300 ms encoder/decoder reset.
    pub fn on_media_reconfigure(&mut self) {
        self.eval_window_min_rtt_ms = None;
        self.last_excess_ms = 0;
        self.consecutive_bad = 0;
        self.fps_bad_streak = 0;
        self.cut_bitrate_this_episode = false;
        self.stall_ticks = 0;
        self.stall_reference_fps = None;
        self.last_stall_check_ms = None;
        if let Some(saved) = self.fps_before_congestion.take() {
            self.network_fps = saved.min(self.ceiling_fps).max(Self::MIN_AUTO_FPS);
        } else if self.is_lan_direct {
            self.network_fps = self.ceiling_fps;
        }
        self.good_restore_streak = 0;
        self.restore_guard_remaining = 0;
        self.excess_sum_window = 0;
        self.excess_count_window = 0;
        self.dynamic_frames_since_adjust = 0;
        self.last_bitrate_adjust_ms = None;
        self.last_bitrate_cut_ms = None;
        self.tier = FlowTier::Green;
    }

    /// Resets RTT baseline & congestion state upon switching between LAN Direct and WAN Relay.
    pub fn on_transport_changed(&mut self, is_lan_direct: bool) {
        self.is_lan_direct = is_lan_direct;
        self.reset_baseline();
        self.startup_clean_streak = 0;
        if is_lan_direct {
            self.startup_ramping = false;
            self.network_fps = self.ceiling_fps;
        } else {
            self.network_fps = self.network_fps.min(self.ceiling_fps);
            self.startup_ramping = self.network_fps < self.ceiling_fps;
        }
    }

    pub const fn tier(&self) -> FlowTier {
        self.tier
    }

    pub const fn target_bitrate_kbps(&self) -> u32 {
        self.target_bitrate_kbps
    }

    pub fn effective_target_fps(&self) -> u8 {
        match self.decoder_fps_cap {
            Some(cap) => self.network_fps.min(cap).max(Self::MIN_AUTO_FPS),
            None => self.network_fps.max(Self::MIN_AUTO_FPS),
        }
    }

    pub const fn network_fps(&self) -> u8 {
        self.network_fps
    }

    pub const fn decoder_fps_cap(&self) -> Option<u8> {
        self.decoder_fps_cap
    }

    pub const fn baseline_rtt_ms(&self) -> u64 {
        match self.baseline.baseline_ms() {
            Some(v) => v,
            None => 0,
        }
    }

    pub const fn last_rtt_ms(&self) -> u64 {
        self.last_rtt_ms
    }

    pub const fn last_excess_ms(&self) -> u64 {
        self.last_excess_ms
    }

    pub fn snapshot(&self) -> ExcessDelayDecision {
        ExcessDelayDecision {
            tier: self.tier,
            target_bitrate_kbps: self.target_bitrate_kbps,
            target_fps: self.effective_target_fps(),
            baseline_rtt_ms: self.baseline_rtt_ms(),
            excess_rtt_ms: self.last_excess_ms,
            bitrate_changed: false,
            evaluated: false,
        }
    }

    /// Updates the independent FPS-only soft cap when the client decode queue stays elevated.
    pub fn on_decoder_queue_depth(&mut self, depth: u16, now_ms: u64) {
        if depth > Self::DECODER_HIGH_DEPTH {
            let since = *self.high_depth_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= Self::MIN_EVAL_INTERVAL_MS
                && self
                    .last_depth_adjust_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= Self::MIN_EVAL_INTERVAL_MS)
            {
                let cur = self.decoder_fps_cap.unwrap_or(self.network_fps);
                let next = ((cur as u32 * 80) / 100)
                    .max(Self::MIN_DECODER_CAP_FPS as u32)
                    .min(cur.saturating_sub(1).max(Self::MIN_DECODER_CAP_FPS) as u32)
                    as u8;
                self.decoder_fps_cap = Some(next);
                self.last_depth_adjust_ms = Some(now_ms);
            }
        } else if depth <= Self::DECODER_LOW_DEPTH {
            self.high_depth_since_ms = None;
            if let Some(cur) = self.decoder_fps_cap {
                if self
                    .last_depth_adjust_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= Self::MIN_EVAL_INTERVAL_MS)
                {
                    let next = ((cur as u32 * 120) / 100)
                        .max(cur as u32 + 2)
                        .min(self.ceiling_fps as u32) as u8;
                    self.decoder_fps_cap = if next >= self.ceiling_fps {
                        None
                    } else {
                        Some(next)
                    };
                    self.last_depth_adjust_ms = Some(now_ms);
                }
            }
        } else {
            self.high_depth_since_ms = None;
        }
    }

    /// Applies progressive braking only when the oldest unacknowledged video frame has waited
    /// strictly longer than `PROBE_STALL_BRAKE_MS` (`2 s`). Evaluated at most once per second.
    pub fn on_unacked_probe_age(&mut self, oldest_unacked_ms: u64, now_ms: u64) -> ExcessDelayDecision {
        if oldest_unacked_ms <= Self::PROBE_STALL_BRAKE_MS {
            return self.snapshot();
        }
        if self
            .last_stall_check_ms
            .is_some_and(|t| now_ms.saturating_sub(t) < Self::MIN_EVAL_INTERVAL_MS)
        {
            return self.snapshot();
        }
        self.last_stall_check_ms = Some(now_ms);
        self.eval_window_min_rtt_ms = None;
        let prev_br = self.target_bitrate_kbps;
        self.startup_ramping = false;
        self.bitrate_startup_ramping = false;
        self.startup_clean_streak = 0;
        self.good_restore_streak = 0;
        if self.fps_before_congestion.is_none() {
            self.fps_before_congestion = Some(self.network_fps);
        }
        let ref_fps = *self.stall_reference_fps.get_or_insert(self.network_fps);
        self.stall_ticks = self.stall_ticks.saturating_add(1);
        let shift = (self.stall_ticks as u32).min(4);
        self.network_fps = (ref_fps >> shift).max(Self::MIN_AUTO_FPS);
        if self.stall_ticks >= 2
            && self
                .last_bitrate_cut_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= Self::ADJUST_BITRATE_INTERVAL_MS)
        {
            self.target_bitrate_kbps = ((self.target_bitrate_kbps as u64 * 80) / 100)
                .max(self.min_bitrate_kbps as u64) as u32;
            self.cut_bitrate_this_episode = true;
            self.last_bitrate_cut_ms = Some(now_ms);
            self.last_bitrate_adjust_ms = Some(now_ms);
            self.excess_sum_window = 0;
            self.excess_count_window = 0;
            self.dynamic_frames_since_adjust = 0;
        }
        self.last_excess_ms = oldest_unacked_ms.saturating_sub(self.baseline_rtt_ms());
        self.tier = if self.stall_ticks >= 2 {
            FlowTier::Red
        } else {
            FlowTier::Yellow
        };
        ExcessDelayDecision {
            tier: self.tier,
            target_bitrate_kbps: self.target_bitrate_kbps,
            target_fps: self.effective_target_fps(),
            baseline_rtt_ms: self.baseline_rtt_ms(),
            excess_rtt_ms: self.last_excess_ms,
            bitrate_changed: self.target_bitrate_kbps != prev_br,
            evaluated: true,
        }
    }

    /// Consumes a fresh end-to-end RTT sample (`ms`), downsampling QoS state transitions to at
    /// most one evaluation per `max(1000 ms, baseline_rtt_ms)`.
    pub fn on_rtt_sample(&mut self, rtt_ms: u64, now_ms: u64) -> ExcessDelayDecision {
        if rtt_ms == 0 {
            return self.snapshot();
        }
        self.last_rtt_ms = rtt_ms;
        // Track the standing-queue floor (minimum RTT) observed across the entire evaluation
        // window so periodic transient proxy jitter spikes (e.g. 120 ms spikes landing right on
        // the 1 s boundary while other samples drained cleanly) cannot mimic sustained bloat.
        let window_min = self
            .eval_window_min_rtt_ms
            .map_or(rtt_ms, |prev| prev.min(rtt_ms));
        self.eval_window_min_rtt_ms = Some(window_min);
        let min_gap = self.baseline_rtt_ms().max(Self::MIN_EVAL_INTERVAL_MS);
        if self
            .last_eval_ms
            .is_some_and(|t| now_ms.saturating_sub(t) < min_gap)
        {
            self.last_excess_ms = self.baseline.excess_ms(rtt_ms);
            return self.snapshot();
        }
        self.last_eval_ms = Some(now_ms);
        let sample_rtt_ms = self.eval_window_min_rtt_ms.take().unwrap_or(rtt_ms);
        let was_stalled = self.stall_ticks > 0;
        self.stall_ticks = 0;
        self.stall_reference_fps = None;
        self.last_stall_check_ms = None;

        // Suppress baseline upward drift during transient congestion spikes (< 12 consecutive
        // congested evals) or active probe stalls so short standing bufferbloat queues cannot be
        // absorbed into the RTT baseline, while allowing genuine sustained upward route shifts
        // (e.g. Wi-Fi -> cellular +150ms handoff) to re-baseline instead of freezing permanently.
        let prev_baseline = self.baseline.baseline_ms();
        let prev_excess = prev_baseline
            .map(|base| sample_rtt_ms.saturating_sub(base))
            .unwrap_or(0);
        let suppress_baseline_rise = was_stalled
            || (self.consecutive_bad < Self::REBASELINE_AFTER_CONGESTED_EVALS
                && (prev_excess >= Self::EXCESS_CONGESTION_MS
                    || (self.consecutive_bad > 0
                        && prev_baseline.is_some_and(|base| sample_rtt_ms > base))));

        let baseline_ms = self.baseline.record(sample_rtt_ms, suppress_baseline_rise);
        let excess_ms = sample_rtt_ms.saturating_sub(baseline_ms);
        self.last_excess_ms = excess_ms;
        let prev_br = self.target_bitrate_kbps;

        self.excess_sum_window = self.excess_sum_window.saturating_add(excess_ms);
        self.excess_count_window = self.excess_count_window.saturating_add(1);
        if self.last_bitrate_adjust_ms.is_none() {
            self.last_bitrate_adjust_ms = Some(now_ms);
        }

        if excess_ms < Self::EXCESS_CONGESTION_MS {
            // Single clean reply clears all congestion streaks so isolated proxy jitter spikes
            // (e.g. 1-in-4 ~485 ms jumps) never compound into bitrate/FPS collapse.
            self.consecutive_bad = 0;
            self.fps_bad_streak = 0;
            self.cut_bitrate_this_episode = false;
            self.restore_guard_remaining = self.restore_guard_remaining.saturating_sub(1);

            if self.startup_ramping {
                if excess_ms < Self::EXCESS_STARTUP_FAST_MS {
                    self.startup_clean_streak = self.startup_clean_streak.saturating_add(1);
                    if self.startup_clean_streak >= 2 {
                        self.network_fps = self.network_fps.saturating_mul(2).min(self.ceiling_fps);
                        self.startup_clean_streak = 0;
                        if self.network_fps >= self.ceiling_fps {
                            self.startup_ramping = false;
                        }
                    }
                } else {
                    // Normal non-congested jitter (50..149ms): reset fast-double streak, but still
                    // climb gently (+5 fps per clean eval window) so WAN/proxy sessions never freeze
                    // at startup FPS.
                    self.startup_clean_streak = 0;
                    self.network_fps = self.network_fps.saturating_add(5).min(self.ceiling_fps);
                    if self.network_fps >= self.ceiling_fps {
                        self.startup_ramping = false;
                    }
                }
            } else if let Some(saved) = self.fps_before_congestion {
                let goal = saved.min(self.ceiling_fps);
                self.good_restore_streak = self.good_restore_streak.saturating_add(1);
                if self.good_restore_streak == 1 {
                    let bump = ((self.network_fps as u32 * 110) / 100)
                        .max(self.network_fps as u32 + 1)
                        .min(goal as u32) as u8;
                    self.network_fps = bump;
                } else {
                    self.network_fps = goal;
                    self.fps_before_congestion = None;
                    self.good_restore_streak = 0;
                    self.restore_guard_remaining = Self::RESTORE_GUARD_SAMPLES;
                }
            } else if self.network_fps < self.ceiling_fps {
                self.network_fps = self.network_fps.saturating_add(2).min(self.ceiling_fps);
            }

            let adjust_interval_ms = if self.bitrate_startup_ramping && excess_ms < 50 {
                Self::STARTUP_ADJUST_INTERVAL_MS
            } else {
                Self::ADJUST_BITRATE_INTERVAL_MS
            };
            let min_frames = if self.bitrate_startup_ramping {
                Self::STARTUP_MIN_FRAMES
            } else {
                Self::DYNAMIC_SCREEN_MIN_FRAMES
            };
            if self
                .last_bitrate_adjust_ms
                .is_some_and(|t| now_ms.saturating_sub(t) >= adjust_interval_ms)
            {
                let avg_excess = self.excess_sum_window / (self.excess_count_window.max(1) as u64);
                if avg_excess < Self::EXCESS_CONGESTION_MS
                    && self.dynamic_frames_since_adjust >= min_frames
                    && self.target_bitrate_kbps < self.max_bitrate_kbps
                {
                    let fast_lan_ramp = self.is_lan_direct
                        || (baseline_ms > 0 && baseline_ms <= 30 && avg_excess < 50);
                    let startup_boost = self.bitrate_startup_ramping && avg_excess < 50;
                    let pct: u64 = if fast_lan_ramp || startup_boost {
                        125
                    } else if avg_excess < 50 {
                        115
                    } else if avg_excess < 100 {
                        110
                    } else {
                        105
                    };
                    let max_step = if fast_lan_ramp || startup_boost {
                        (self.target_bitrate_kbps as u64 / 4).clamp(1_500, 2_500)
                    } else if avg_excess < 50 {
                        ((self.target_bitrate_kbps as u64) * 15 / 100).clamp(300, 1_500)
                    } else if self.target_bitrate_kbps >= 2_000 {
                        300
                    } else {
                        150
                    };
                    let desired = ((self.target_bitrate_kbps as u64 * pct) / 100)
                        .max(self.target_bitrate_kbps as u64 + 50);
                    let capped = desired.min(self.target_bitrate_kbps as u64 + max_step);
                    self.target_bitrate_kbps = capped.min(self.max_bitrate_kbps as u64) as u32;
                    if self.target_bitrate_kbps >= self.max_bitrate_kbps {
                        self.bitrate_startup_ramping = false;
                    }
                }
                self.excess_sum_window = 0;
                self.excess_count_window = 0;
                self.dynamic_frames_since_adjust = 0;
                self.last_bitrate_adjust_ms = Some(now_ms);
            }
        } else {
            self.startup_ramping = false;
            self.bitrate_startup_ramping = false;
            self.startup_clean_streak = 0;
            self.good_restore_streak = 0;
            self.consecutive_bad = self.consecutive_bad.saturating_add(1);

            let can_cut_br = self
                .last_bitrate_cut_ms
                .is_none_or(|t| now_ms.saturating_sub(t) >= Self::ADJUST_BITRATE_INTERVAL_MS);
            if self.consecutive_bad >= 2 && can_cut_br {
                let pct: u64 = if excess_ms >= Self::EXCESS_SEVERE_MS {
                    60
                } else if excess_ms >= 600 {
                    75
                } else if excess_ms >= 350 {
                    85
                } else {
                    90
                };
                self.target_bitrate_kbps = ((self.target_bitrate_kbps as u64 * pct) / 100)
                    .max(self.min_bitrate_kbps as u64) as u32;
                self.cut_bitrate_this_episode = true;
                self.last_bitrate_cut_ms = Some(now_ms);
                self.last_bitrate_adjust_ms = Some(now_ms);
                self.excess_sum_window = 0;
                self.excess_count_window = 0;
                self.dynamic_frames_since_adjust = 0;
            }

            if self.target_bitrate_kbps <= self.min_bitrate_kbps
                || self.cut_bitrate_this_episode
                || excess_ms >= Self::EXCESS_SEVERE_MS
            {
                self.fps_bad_streak = self.fps_bad_streak.saturating_add(1);
                let severe = excess_ms >= Self::EXCESS_SEVERE_MS && self.consecutive_bad >= 2;
                let failed_restore = self.restore_guard_remaining > 0 && self.consecutive_bad >= 2;
                let should_cut_fps = severe
                    || failed_restore
                    || self.fps_bad_streak >= 3
                    || (self.cut_bitrate_this_episode && self.fps_bad_streak >= 2);
                if should_cut_fps {
                    let remembered = self.fps_before_congestion.unwrap_or(self.network_fps);
                    self.fps_before_congestion = Some(if failed_restore {
                        ((remembered as u32 * 75) / 100).max(Self::MIN_AUTO_FPS as u32) as u8
                    } else {
                        remembered
                    });
                    let keep_pct: u32 = if severe || failed_restore { 50 } else { 80 };
                    self.network_fps = ((self.network_fps as u32 * keep_pct) / 100)
                        .max(Self::MIN_AUTO_FPS as u32) as u8;
                    self.fps_bad_streak = 0;
                    self.restore_guard_remaining = 0;
                }
            }
        }

        self.tier = if excess_ms >= Self::EXCESS_SEVERE_MS && self.consecutive_bad >= 2 {
            FlowTier::Red
        } else if excess_ms >= Self::EXCESS_YELLOW_DISPLAY_MS {
            FlowTier::Yellow
        } else {
            FlowTier::Green
        };

        ExcessDelayDecision {
            tier: self.tier,
            target_bitrate_kbps: self.target_bitrate_kbps,
            target_fps: self.effective_target_fps(),
            baseline_rtt_ms: baseline_ms,
            excess_rtt_ms: excess_ms,
            bitrate_changed: self.target_bitrate_kbps != prev_br,
            evaluated: true,
        }
    }
}

#[cfg(test)]
mod excess_delay_tests {
    use super::*;

    #[test]
    fn periodic_one_in_four_proxy_spikes_never_back_off() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(60));
        assert_eq!(qos.target_bitrate_kbps(), 4_000);
        assert_eq!(qos.effective_target_fps(), 30);

        let pattern = [148u64, 152, 145, 488];
        for i in 0..40u64 {
            for _ in 0..10 {
                qos.record_dynamic_frame();
            }
            let rtt = pattern[(i as usize) % pattern.len()];
            let d = qos.on_rtt_sample(rtt, i * 1_050);
            assert!(
                d.target_bitrate_kbps >= 4_000,
                "isolated spike at step {i} cut bitrate to {}",
                d.target_bitrate_kbps
            );
        }
        assert_eq!(qos.effective_target_fps(), 60);
        assert!(qos.target_bitrate_kbps() > 4_000);
    }

    #[test]
    fn moderate_proxy_jitter_never_freezes_startup_fps() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(60));
        assert_eq!(qos.effective_target_fps(), 30);
        // Seed 100ms baseline, then feed steady 180ms RTTs (80ms excess: in 50..149ms jitter band).
        qos.on_rtt_sample(100, 0);
        let mut d = qos.snapshot();
        for i in 1..=8u64 {
            d = qos.on_rtt_sample(180, i * 1_100);
        }
        assert_eq!(d.target_fps, 60);
    }

    #[test]
    fn high_rate_acks_are_downsampled_to_once_per_second() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(30));
        qos.on_rtt_sample(150, 0);
        qos.on_rtt_sample(150, 1_100);
        qos.on_rtt_sample(150, 2_200);
        assert_eq!(qos.effective_target_fps(), 30);

        // Burst of 20 bad samples within 500ms must count as at most 1 evaluation (no cut).
        for step in 0..20u64 {
            let d = qos.on_rtt_sample(460, 3_300 + step * 25);
            assert_eq!(d.target_bitrate_kbps, 4_000);
            assert_eq!(d.target_fps, 30);
        }
    }

    #[test]
    fn sustained_queue_cuts_bitrate_before_fps_and_recovers_fps() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 12_000,
            initial_bitrate_kbps: 3_000,
            ceiling_fps: 30,
            startup_fps: 30,
            is_lan_direct: false,
        });
        qos.on_rtt_sample(160, 0);
        qos.on_rtt_sample(160, 1_100);

        // Two consecutive congested samples past the 3s bitrate window cut bitrate first.
        qos.on_rtt_sample(420, 2_200);
        let d_cut = qos.on_rtt_sample(430, 3_300);
        assert!(d_cut.target_bitrate_kbps < 3_000);
        assert_eq!(d_cut.target_fps, 30);

        // Continued congestion lowers FPS smoothly (-20% to 24).
        let d_fps = qos.on_rtt_sample(440, 4_400);
        assert_eq!(d_fps.target_fps, 24);

        // Two clean replies restore FPS (+10% then back to 30).
        let d_r1 = qos.on_rtt_sample(165, 5_500);
        assert!(d_r1.target_fps > 24 && d_r1.target_fps < 30);
        let d_r2 = qos.on_rtt_sample(162, 6_600);
        assert_eq!(d_r2.target_fps, 30);
    }

    #[test]
    fn steady_high_baseline_rtt_produces_zero_excess_and_ramps_fps() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(30));
        qos.on_rtt_sample(310, 0);
        qos.on_rtt_sample(315, 1_100);
        let d = qos.on_rtt_sample(312, 2_200);
        assert_eq!(d.tier, FlowTier::Green);
        assert!(d.excess_rtt_ms < 10);
        assert_eq!(d.target_fps, 30);
    }

    #[test]
    fn decoder_queue_depth_soft_caps_fps_without_cutting_bitrate() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(30));
        qos.set_ceiling_fps(30, true);
        let br0 = qos.target_bitrate_kbps();
        qos.on_decoder_queue_depth(8, 0);
        assert_eq!(qos.effective_target_fps(), 30);
        qos.on_decoder_queue_depth(8, 1_050);
        assert!(qos.effective_target_fps() < 30);
        assert_eq!(qos.target_bitrate_kbps(), br0);
    }

    #[test]
    fn eval_window_min_filters_transient_proxy_spikes_but_catches_standing_queue() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(30));
        qos.set_target_bitrate_kbps(3_000);
        qos.set_ceiling_fps(30, true);
        qos.on_rtt_sample(320, 0);

        // Even when a 520 ms jitter spike lands right at each 1 s boundary, an intra-window
        // drained sample (340 ms) proves there is no standing queue, so bitrate stays intact.
        for sec in 1..=6u64 {
            let base_t = sec * 1_100;
            qos.on_rtt_sample(340, base_t - 300);
            let d = qos.on_rtt_sample(520, base_t);
            assert_eq!(d.target_bitrate_kbps, 3_000);
            assert_eq!(d.target_fps, 30);
        }

        // When every sample inside consecutive 1 s windows stays elevated (standing bloat),
        // backoff fires as expected.
        for sec in 7..=10u64 {
            let base_t = sec * 1_100;
            qos.on_rtt_sample(540, base_t - 500);
            qos.on_rtt_sample(560, base_t - 200);
            qos.on_rtt_sample(550, base_t);
        }
        assert!(qos.target_bitrate_kbps() < 3_000);
    }

    #[test]
    fn sustained_upward_route_shift_rebaselines_and_recovers_green() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 12_000,
            initial_bitrate_kbps: 4_000,
            ceiling_fps: 30,
            startup_fps: 30,
            is_lan_direct: false,
        });
        for i in 0..10u64 {
            let d = qos.on_rtt_sample(40, i * 1_100);
            assert_eq!(d.tier, FlowTier::Green);
        }
        assert_eq!(qos.baseline_rtt_ms(), 40);

        // Permanent Wi-Fi -> cellular +160ms handoff (200ms with modest jitter).
        let shifted = [200u64, 204, 198, 202];
        let mut last = qos.snapshot();
        for i in 0..45u64 {
            for _ in 0..8 {
                qos.record_dynamic_frame();
            }
            let rtt = shifted[(i as usize) % shifted.len()];
            last = qos.on_rtt_sample(rtt, 15_000 + i * 1_100);
        }
        assert!(
            last.baseline_rtt_ms >= 190,
            "expected sustained +160ms route shift to re-baseline near 200ms, got {}",
            last.baseline_rtt_ms
        );
        assert_eq!(last.tier, FlowTier::Green);
        assert_eq!(last.target_fps, 30);
    }

    #[test]
    fn p2p_wan_default_bounds_and_bitrates() {
        let low = ExcessDelayQosConfig::p2p_wan_default(5);
        assert_eq!(low.min_bitrate_kbps, 1_500);
        assert_eq!(low.initial_bitrate_kbps, 6_000);
        assert_eq!(low.max_bitrate_kbps, 24_000);
        assert_eq!(low.ceiling_fps, 15);
        assert!(!low.is_lan_direct);

        let high = ExcessDelayQosConfig::p2p_wan_default(120);
        assert_eq!(high.ceiling_fps, 120);
    }

    #[test]
    fn severe_congestion_cuts_bitrate_immediately_after_upward_ramp() {
        let mut qos = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(60));
        let mut t = 0u64;
        // Seed baseline at 50ms and trigger an upward bitrate ramp.
        for _ in 0..5 {
            for _ in 0..8 {
                qos.record_dynamic_frame();
            }
            qos.on_rtt_sample(50, t);
            t += 1_100;
        }
        let br_after_ramp = qos.target_bitrate_kbps();
        assert!(br_after_ramp > 4_000, "expected ramp above 4000, got {br_after_ramp}");

        // Immediately inject 2 severe congestion samples within 3s of the upward ramp.
        // Bitrate cut must NOT be blocked by the upward ramp cooldown.
        qos.on_rtt_sample(1_200, t);
        t += 1_050;
        let dec = qos.on_rtt_sample(1_200, t);
        assert!(
            dec.target_bitrate_kbps < br_after_ramp,
            "expected immediate bitrate cut after ramp ({} -> {})",
            br_after_ramp,
            dec.target_bitrate_kbps
        );

        // Stall cut via `on_unacked_probe_age` also uses `last_bitrate_cut_ms` rather than
        // upward ramp cooldown (and respects the cut cooldown right after a cut).
        let mut qos2 = ExcessDelayQos::new(ExcessDelayQosConfig::wan_default(60));
        let mut t2 = 0u64;
        for _ in 0..5 {
            for _ in 0..8 {
                qos2.record_dynamic_frame();
            }
            qos2.on_rtt_sample(50, t2);
            t2 += 1_100;
        }
        let ramped2 = qos2.target_bitrate_kbps();
        assert!(ramped2 > 4_000);
        qos2.on_unacked_probe_age(2_500, t2);
        let stall_dec = qos2.on_unacked_probe_age(3_500, t2 + 1_050);
        assert!(stall_dec.target_bitrate_kbps < ramped2);
        let br_after_stall = stall_dec.target_bitrate_kbps;
        // Resuming RTT congestion 1s later must NOT double-cut within ADJUST_BITRATE_INTERVAL_MS.
        qos2.on_rtt_sample(1_200, t2 + 2_100);
        let after_resume = qos2.on_rtt_sample(1_200, t2 + 3_200);
        assert_eq!(after_resume.target_bitrate_kbps, br_after_stall);
    }
}
