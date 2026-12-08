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
