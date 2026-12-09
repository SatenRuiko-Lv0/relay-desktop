use core_proto::{
    FlowConfig, FlowController, FlowDecision, FlowInput, FlowTier, IdrReason, MediaAck,
    QualityConfig, VideoCodec,
};
use serde::{Deserialize, Serialize};

use crate::error::HostError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowStateLabel {
    Green,
    Yellow,
    Hold,
    Red,
    Draining,
}

impl FlowStateLabel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Hold => "Hold",
            Self::Red => "Red",
            Self::Draining => "Draining",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreEncodePacing {
    /// Minimum wall-clock interval between encoded frames (smooth adaptive FPS: 60 -> 30 -> 20 -> 15).
    pub min_interval_ms: u64,
    /// When `true`, the network pipe is already at its BDP in-flight ceiling; wait BEFORE encoding
    /// the next raw BGRA frame so the H.264 P-frame reference chain stays 100% intact (zero forced IDRs!).
    pub should_pause: bool,
}

impl PreEncodePacing {
    /// Returns the effective pacing threshold in milliseconds, applying a steady-state `-4ms`
    /// capture jitter tolerance (`base_interval_ms.saturating_sub(4)`) when uncongested so 60fps
    /// streams with minor DXGI/WGC arrival jitter never halve to 30fps, while preserving full
    /// `min_interval_ms` throttling during Yellow/Red congestion.
    pub fn effective_min_interval_ms(&self, target_fps: u8) -> u64 {
        let base_interval_ms = (1_000 / target_fps.max(1) as u64).max(4);
        if self.min_interval_ms <= base_interval_ms {
            base_interval_ms.saturating_sub(4)
        } else {
            self.min_interval_ms
        }
    }
}

/// Bridges `core_proto::FlowController` with host encoder bitrate, pre-encode adaptive FPS pacing,
/// `MEDIA_ACK`, `QUALITY_CONFIG`, and `REQUEST_IDR`.
pub struct HostFlowBridge {
    controller: FlowController,
    state_label: FlowStateLabel,
    last_sent_video_seq: u32,
    last_decoded_video_seq: u32,
    last_send_stall_ms: u64,
    ewma_rtt_ms: u64,
    ewma_rtt_f64: f64,
    raw_rtt_ms: u64,
    consecutive_spike_samples: u8,
    forced_idr_count: u64,
    pending_force_idr: bool,
    quality_config: QualityConfig,
    user_quality_override: bool,
}

impl HostFlowBridge {
    pub fn new(initial_cfg: FlowConfig) -> Result<Self, HostError> {
        let controller = FlowController::new(initial_cfg)?;
        let quality_config = QualityConfig {
            max_bitrate_kbps: initial_cfg.max_bitrate_kbps,
            min_bitrate_kbps: initial_cfg.min_bitrate_kbps,
            prefer_codec: VideoCodec::H264,
        };
        Ok(Self {
            controller,
            state_label: FlowStateLabel::Green,
            last_sent_video_seq: 0,
            last_decoded_video_seq: 0,
            last_send_stall_ms: 0,
            ewma_rtt_ms: 0,
            ewma_rtt_f64: 0.0,
            raw_rtt_ms: 0,
            consecutive_spike_samples: 0,
            forced_idr_count: 0,
            pending_force_idr: true,
            quality_config,
            user_quality_override: false,
        })
    }

    pub fn ewma_rtt_ms(&self) -> u64 {
        self.ewma_rtt_ms
    }

    pub fn raw_rtt_ms(&self) -> u64 {
        self.raw_rtt_ms
    }

    pub fn state_label(&self) -> FlowStateLabel {
        self.state_label
    }

    pub fn target_bitrate_kbps(&self) -> u32 {
        self.controller.target_bitrate_kbps()
    }

    pub fn forced_idr_count(&self) -> u64 {
        self.forced_idr_count
    }

    pub fn quality_config(&self) -> QualityConfig {
        self.quality_config
    }

    pub fn in_flight_frames(&self) -> u32 {
        self.last_sent_video_seq
            .saturating_sub(self.last_decoded_video_seq)
    }

    pub fn on_media_ack(&mut self, ack: MediaAck) {
        if ack.last_decoded_seq > self.last_decoded_video_seq {
            self.last_decoded_video_seq = ack.last_decoded_seq;
        }
    }

    pub fn on_idr_requested(&mut self, _reason: IdrReason) {
        self.pending_force_idr = true;
        self.forced_idr_count = self.forced_idr_count.saturating_add(1);
    }

    pub fn request_session_idr(&mut self) {
        self.pending_force_idr = true;
    }

    pub fn take_pending_force_idr(&mut self) -> bool {
        let v = self.pending_force_idr;
        self.pending_force_idr = false;
        v
    }

    pub fn apply_quality_config(&mut self, qc: QualityConfig) -> Result<(), HostError> {
        qc.validate()?;
        self.controller
            .set_bitrate_bounds(qc.min_bitrate_kbps, qc.max_bitrate_kbps)?;
        // Immediately lift target bitrate toward the requested preset instead of waiting
        // tens of seconds to slowly ramp up from a prior congestion dip.
        let desired = ((qc.max_bitrate_kbps as u64 * 85) / 100) as u32;
        if self.controller.target_bitrate_kbps() < desired {
            self.controller.set_target_bitrate_kbps(desired);
        }
        self.quality_config = qc;
        self.user_quality_override = true;
        Ok(())
    }

    /// Tunes default bitrate floor/ceiling and target for same-LAN direct links vs WAN VPS relays
    /// unless the client explicitly chose a manual `QualityConfig` preset during this session.
    pub fn apply_transport_profile(&mut self, is_lan_direct: bool) {
        if self.user_quality_override {
            return;
        }
        if is_lan_direct {
            let _ = self.controller.set_bitrate_bounds(8_000, 35_000);
            if self.controller.target_bitrate_kbps() < 16_000 {
                self.controller.set_target_bitrate_kbps(16_000);
            }
            self.quality_config.min_bitrate_kbps = 8_000;
            self.quality_config.max_bitrate_kbps = 35_000;
        } else {
            // WAN relay (RustDesk-style conservative start, zero initial bufferbloat):
            // start at 4.5 Mbps and allow graceful floor down to 800 kbps on congested 4G/cross-border links.
            let _ = self.controller.set_bitrate_bounds(800, 12_000);
            if self.controller.target_bitrate_kbps() > 4_500 {
                self.controller.set_target_bitrate_kbps(4_500);
            }
            self.quality_config.min_bitrate_kbps = 800;
            self.quality_config.max_bitrate_kbps = 12_000;
        }
    }

    /// RustDesk-style pre-encode pacing: adapts frame cadence (`target_fps -> 30 -> 20 -> 15 -> 10 fps`)
    /// as `in_flight_frames` rises above link BDP so live WAN streams match link bandwidth smoothly
    /// without building bufferbloat or tripping `Red`, while only pausing P-frames once `Red`
    /// backpressure or severe socket stall (`>= 250ms`) is actually entered.
    pub fn pre_encode_pacing(&self, target_fps: u8, is_lan_direct: bool) -> PreEncodePacing {
        let fps = target_fps.max(1) as u64;
        let base_interval_ms = (1_000 / fps).max(4);
        let in_flight = self.in_flight_frames();
        let stall = self.last_send_stall_ms;
        let in_red = matches!(self.state_label, FlowStateLabel::Red | FlowStateLabel::Draining);

        if is_lan_direct {
            let should_pause = in_red || stall >= 250;
            let min_interval_ms = if in_flight >= 8 || stall >= 50 {
                base_interval_ms.max(33)
            } else {
                base_interval_ms
            };
            return PreEncodePacing {
                min_interval_ms,
                should_pause,
            };
        }

        let eff_rtt_ms = if self.ewma_rtt_ms > 0 {
            self.ewma_rtt_ms.clamp(30, 500)
        } else {
            120
        };
        let raw_bdp = (eff_rtt_ms * fps) / 1_000;
        let bdp_frames = if stall < 45 {
            raw_bdp.clamp(2, 24) as u32
        } else {
            raw_bdp.clamp(2, 12) as u32
        };
        let soft_limit = bdp_frames.saturating_add(2);

        let should_pause = in_red || stall >= 250;
        let min_interval_ms = if in_flight >= soft_limit + 4 || stall >= 100 {
            base_interval_ms.max(100) // 10 fps under heavy WAN load
        } else if in_flight >= soft_limit + 2 || stall >= 70 {
            base_interval_ms.max(66) // 15 fps
        } else if in_flight >= soft_limit || stall >= 45 {
            base_interval_ms.max(50) // 20 fps
        } else if in_flight >= bdp_frames || stall >= 25 {
            base_interval_ms.max(33) // 30 fps
        } else {
            base_interval_ms
        };
        PreEncodePacing {
            min_interval_ms,
            should_pause,
        }
    }

    pub fn record_sent_video_frame(&mut self, send_stall_ms: u64) {
        self.last_sent_video_seq = self.last_sent_video_seq.saturating_add(1);
        self.last_send_stall_ms = send_stall_ms;
    }

    /// Records a sent video frame using the exact wire `seq_id` assigned by `MediaSendCipher`
    /// so `in_flight_frames()` matches `MediaAck.last_decoded_seq` even across interleaved
    /// `VideoConfig` and audio frames (which also advance `MediaSendCipher::next_seq`).
    pub fn record_sent_video_frame_with_seq(&mut self, wire_seq: u32, send_stall_ms: u64) {
        if wire_seq > self.last_sent_video_seq {
            self.last_sent_video_seq = wire_seq;
        } else {
            self.last_sent_video_seq = self.last_sent_video_seq.saturating_add(1);
        }
        self.last_send_stall_ms = send_stall_ms;
    }

    pub fn last_send_stall_ms(&self) -> u64 {
        self.last_send_stall_ms
    }

    pub fn evaluate_tick(&mut self, send_stall_ms: u64, rtt_ms: u64, now_ms: u64) -> FlowDecision {
        self.last_send_stall_ms = send_stall_ms;
        self.raw_rtt_ms = rtt_ms;
        if rtt_ms > 0 {
            if self.ewma_rtt_f64 <= 0.0 {
                self.ewma_rtt_f64 = rtt_ms as f64;
                self.ewma_rtt_ms = rtt_ms;
                self.consecutive_spike_samples = 0;
            } else if rtt_ms > self.ewma_rtt_ms.saturating_mul(2) && rtt_ms > 200 {
                // SoftBank transient spike outlier resistance: damp isolated 1-2 sample spikes
                // so a single 500ms jitter burst does not violently distort EWMA RTT or BDP.
                self.consecutive_spike_samples = self.consecutive_spike_samples.saturating_add(1);
                if self.consecutive_spike_samples <= 2 {
                    let capped = (self.ewma_rtt_f64 * 2.0).min(rtt_ms as f64);
                    self.ewma_rtt_f64 = (self.ewma_rtt_f64 * 15.0 + capped) / 16.0;
                } else {
                    self.ewma_rtt_f64 = (self.ewma_rtt_f64 * 7.0 + rtt_ms as f64) / 8.0;
                }
                self.ewma_rtt_ms = self.ewma_rtt_f64.round() as u64;
            } else {
                self.consecutive_spike_samples = 0;
                self.ewma_rtt_f64 = (self.ewma_rtt_f64 * 7.0 + rtt_ms as f64) / 8.0;
                self.ewma_rtt_ms = self.ewma_rtt_f64.round() as u64;
            }
        }
        let smoothed_rtt = if self.ewma_rtt_ms > 0 {
            self.ewma_rtt_ms
        } else {
            rtt_ms
        };
        let in_flight = self.in_flight_frames();
        let decision = self.controller.on_tick(FlowInput {
            in_flight_frames: in_flight,
            send_stall_ms,
            rtt_ms: smoothed_rtt,
            now_ms,
        });

        self.state_label = match decision.tier {
            FlowTier::Red => {
                if in_flight >= 14 || send_stall_ms >= 120 {
                    FlowStateLabel::Red
                } else {
                    FlowStateLabel::Draining
                }
            }
            FlowTier::Yellow => {
                if in_flight < 6 && (20..30).contains(&send_stall_ms) {
                    FlowStateLabel::Hold
                } else {
                    FlowStateLabel::Yellow
                }
            }
            FlowTier::Green => {
                if (20..30).contains(&send_stall_ms) {
                    FlowStateLabel::Hold
                } else {
                    FlowStateLabel::Green
                }
            }
        };

        if decision.force_idr {
            self.pending_force_idr = true;
            self.forced_idr_count = self.forced_idr_count.saturating_add(1);
        }

        decision
    }

    pub fn reset_for_new_session(&mut self) {
        let default_cfg = FlowConfig::default();
        if let Ok(fresh) = FlowController::new(default_cfg) {
            self.controller = fresh;
        }
        self.quality_config = QualityConfig {
            max_bitrate_kbps: default_cfg.max_bitrate_kbps,
            min_bitrate_kbps: default_cfg.min_bitrate_kbps,
            prefer_codec: self.quality_config.prefer_codec,
        };
        self.user_quality_override = false;
        self.last_sent_video_seq = 0;
        self.last_decoded_video_seq = 0;
        self.last_send_stall_ms = 0;
        self.ewma_rtt_ms = 0;
        self.ewma_rtt_f64 = 0.0;
        self.raw_rtt_ms = 0;
        self.consecutive_spike_samples = 0;
        self.pending_force_idr = true;
        self.state_label = FlowStateLabel::Green;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_bridge_handles_green_yellow_hold_red_draining_and_idr_recovery() {
        let cfg = FlowConfig {
            min_bitrate_kbps: 1500,
            max_bitrate_kbps: 15000,
            initial_bitrate_kbps: 8000,
            yellow_cut_cooldown_ms: 500,
            green_ramp_cooldown_ms: 1000,
            drain_timeout_ms: 2000,
        };
        let mut bridge = HostFlowBridge::new(cfg).unwrap();

        // Green initial
        let d0 = bridge.evaluate_tick(2, 10, 0);
        assert_eq!(d0.tier, FlowTier::Green);
        assert_eq!(bridge.state_label(), FlowStateLabel::Green);

        // Hold deadband [20ms, 30ms)
        let d_hold = bridge.evaluate_tick(24, 10, 500);
        assert_eq!(bridge.state_label(), FlowStateLabel::Hold);
        assert_eq!(d_hold.target_bitrate_kbps, 8000);

        // Yellow (-25% -> 6000)
        let d_y = bridge.evaluate_tick(35, 10, 1000);
        assert_eq!(d_y.tier, FlowTier::Yellow);
        assert_eq!(bridge.state_label(), FlowStateLabel::Yellow);
        assert_eq!(d_y.target_bitrate_kbps, 6000);

        // Simulate 16 in-flight frames -> Red (proportional -50% -> 3000, not cliff to 1500)
        for _ in 0..16 {
            bridge.record_sent_video_frame(130);
        }
        let d_r = bridge.evaluate_tick(130, 20, 1200);
        assert_eq!(d_r.tier, FlowTier::Red);
        assert_eq!(bridge.state_label(), FlowStateLabel::Red);
        assert!(d_r.should_skip_pframe);
        assert_eq!(d_r.target_bitrate_kbps, 3000);

        // Partial ACK leaves 8 in-flight with stall < 120 -> Draining
        bridge.on_media_ack(MediaAck {
            last_decoded_seq: 8,
            decode_ms: 5,
            recv_queue_depth: 1,
        });
        let d_drain = bridge.evaluate_tick(10, 20, 1300);
        assert_eq!(bridge.state_label(), FlowStateLabel::Draining);
        assert!(d_drain.should_skip_pframe);

        // Drain completes (in_flight == 3 <= 4) -> Yellow + force_idr
        bridge.on_media_ack(MediaAck {
            last_decoded_seq: 13,
            decode_ms: 5,
            recv_queue_depth: 0,
        });
        let d_rec = bridge.evaluate_tick(5, 20, 1400);
        assert_eq!(d_rec.tier, FlowTier::Yellow);
        assert_eq!(bridge.state_label(), FlowStateLabel::Yellow);
        assert!(d_rec.force_idr);
        assert!(!d_rec.should_skip_pframe);
    }

    #[test]
    fn flow_bridge_exits_red_immediately_with_zero_idle_stall_and_tracks_wire_seq() {
        let cfg = FlowConfig {
            min_bitrate_kbps: 1500,
            max_bitrate_kbps: 12000,
            initial_bitrate_kbps: 8000,
            yellow_cut_cooldown_ms: 500,
            green_ramp_cooldown_ms: 1000,
            drain_timeout_ms: 2000,
        };
        let mut bridge = HostFlowBridge::new(cfg).unwrap();

        // Simulate interleaved VideoConfig/audio advancing wire seq_id (10, 15, 22).
        bridge.record_sent_video_frame_with_seq(10, 130);
        bridge.record_sent_video_frame_with_seq(15, 130);
        bridge.record_sent_video_frame_with_seq(22, 130);
        assert_eq!(bridge.in_flight_frames(), 22);

        // Single stall >= 120ms enters Red with proportional -50% cut.
        let d_red = bridge.evaluate_tick(130, 20, 100);
        assert_eq!(d_red.tier, FlowTier::Red);
        assert_eq!(bridge.state_label(), FlowStateLabel::Red);
        assert_eq!(d_red.target_bitrate_kbps, 4000);

        // Client ACKs wire seq 21 (only 1 frame left in flight). Passing idle send_stall_ms = 0
        // MUST exit Red immediately (50ms elapsed, far below 2000ms drain_timeout_ms)!
        bridge.on_media_ack(MediaAck {
            last_decoded_seq: 21,
            decode_ms: 3,
            recv_queue_depth: 0,
        });
        assert_eq!(bridge.in_flight_frames(), 1);
        let d_exit = bridge.evaluate_tick(0, 20, 150);
        assert_eq!(d_exit.tier, FlowTier::Yellow);
        assert_eq!(bridge.state_label(), FlowStateLabel::Yellow);
        assert!(d_exit.force_idr);
        assert!(!d_exit.should_skip_pframe);
    }

    #[test]
    fn transport_profile_boosts_lan_bitrate_and_respects_manual_override() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.apply_transport_profile(true);
        assert!(bridge.target_bitrate_kbps() >= 16_000);
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 8_000);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 35_000);

        // Explicit user quality selection locks profile until next session.
        bridge
            .apply_quality_config(QualityConfig {
                min_bitrate_kbps: 1_000,
                max_bitrate_kbps: 4_000,
                prefer_codec: VideoCodec::H264,
            })
            .unwrap();
        assert_eq!(bridge.target_bitrate_kbps(), 4_000);
        bridge.apply_transport_profile(true);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 4_000);

        bridge.reset_for_new_session();
        bridge.apply_transport_profile(true);
        assert!(bridge.target_bitrate_kbps() >= 16_000);

        // WAN relay starts conservatively at <= 4.5 Mbps with 800 kbps floor and paces FPS smoothly
        bridge.reset_for_new_session();
        bridge.apply_transport_profile(false);
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 800);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 12_000);
        assert!(bridge.target_bitrate_kbps() <= 4_500);

        let p_idle = bridge.pre_encode_pacing(60, false);
        assert!(!p_idle.should_pause);
        assert_eq!(p_idle.min_interval_ms, 16);

        for seq in 1..=14 {
            bridge.record_sent_video_frame_with_seq(seq, 30);
        }
        let p_busy = bridge.pre_encode_pacing(60, false);
        assert!(!p_busy.should_pause);
        assert!(p_busy.min_interval_ms >= 66);
        let _ = bridge.evaluate_tick(130, 40, 1000);
        assert!(bridge.pre_encode_pacing(60, false).should_pause);
    }

    #[test]
    fn ewma_rtt_smoothing_outlier_resistance_bdp_24_and_60fps_jitter_pacing() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();

        // Seed 160ms baseline RTT
        let d1 = bridge.evaluate_tick(2, 160, 100);
        assert_eq!(d1.tier, FlowTier::Green);
        assert_eq!(bridge.ewma_rtt_ms(), 160);

        // Single SoftBank transient 520ms spike (> 2*160) must be damped heavily and NOT collapse bitrate
        let d_spike = bridge.evaluate_tick(2, 520, 200);
        assert_eq!(d_spike.tier, FlowTier::Green);
        assert!(
            bridge.ewma_rtt_ms() < 185,
            "isolated 520ms SoftBank spike should be damped, got ewma={}ms",
            bridge.ewma_rtt_ms()
        );

        // Sustained 400ms RTT (3+ samples) smoothly converges EWMA and scales BDP ceiling up to 24 frames @ 60fps
        for i in 0..24u64 {
            let _ = bridge.evaluate_tick(4, 400, 300 + i * 50);
        }
        assert!(bridge.ewma_rtt_ms() >= 370);
        for seq in 1..=20 {
            bridge.record_sent_video_frame_with_seq(seq, 5);
        }
        // With ewma >= 370ms, 60fps, and stall < 45ms: bdp_frames = (370*60/1000).clamp(2, 24) >= 22,
        // so 20 in-flight frames must NOT self-throttle FPS below 60fps!
        let p_high_rtt = bridge.pre_encode_pacing(60, false);
        assert!(!p_high_rtt.should_pause);
        assert_eq!(p_high_rtt.min_interval_ms, 16);
        assert_eq!(p_high_rtt.effective_min_interval_ms(60), 12);

        // When congested (Yellow/30fps fallback), effective_min_interval_ms preserves full 33ms throttling!
        bridge.record_sent_video_frame_with_seq(25, 30);
        let p_congested = bridge.pre_encode_pacing(60, false);
        assert!(p_congested.min_interval_ms >= 33);
        assert_eq!(
            p_congested.effective_min_interval_ms(60),
            p_congested.min_interval_ms
        );
    }
}
