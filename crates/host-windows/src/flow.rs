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

/// Bridges `core_proto::FlowController` with host encoder bitrate, P-frame skipping,
/// drain-to-IDR recovery, `MEDIA_ACK`, `QUALITY_CONFIG`, and `REQUEST_IDR`.
pub struct HostFlowBridge {
    controller: FlowController,
    state_label: FlowStateLabel,
    last_sent_video_seq: u32,
    last_decoded_video_seq: u32,
    last_send_stall_ms: u64,
    ewma_rtt_ms: u64,
    forced_idr_count: u64,
    pending_force_idr: bool,
    quality_config: QualityConfig,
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
            forced_idr_count: 0,
            pending_force_idr: true,
            quality_config,
        })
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
        self.quality_config = qc;
        Ok(())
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
        self.ewma_rtt_ms = rtt_ms;
        let in_flight = self.in_flight_frames();
        let decision = self.controller.on_tick(FlowInput {
            in_flight_frames: in_flight,
            send_stall_ms,
            rtt_ms,
            now_ms,
        });

        self.state_label = match decision.tier {
            FlowTier::Red => {
                if in_flight >= 8 || send_stall_ms >= 80 {
                    FlowStateLabel::Red
                } else {
                    FlowStateLabel::Draining
                }
            }
            FlowTier::Yellow => {
                if in_flight < 4 && (15..20).contains(&send_stall_ms) {
                    FlowStateLabel::Hold
                } else {
                    FlowStateLabel::Yellow
                }
            }
            FlowTier::Green => {
                if (15..20).contains(&send_stall_ms) {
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
        if let Ok(fresh) = FlowController::new(*self.controller.config()) {
            self.controller = fresh;
        }
        self.last_sent_video_seq = 0;
        self.last_decoded_video_seq = 0;
        self.last_send_stall_ms = 0;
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

        // Hold deadband [15ms, 20ms)
        let d_hold = bridge.evaluate_tick(17, 10, 500);
        assert_eq!(bridge.state_label(), FlowStateLabel::Hold);
        assert_eq!(d_hold.target_bitrate_kbps, 8000);

        // Yellow (-25% -> 6000)
        let d_y = bridge.evaluate_tick(25, 10, 1000);
        assert_eq!(d_y.tier, FlowTier::Yellow);
        assert_eq!(bridge.state_label(), FlowStateLabel::Yellow);
        assert_eq!(d_y.target_bitrate_kbps, 6000);

        // Simulate 10 in-flight frames -> Red
        for _ in 0..10 {
            bridge.record_sent_video_frame(90);
        }
        let d_r = bridge.evaluate_tick(90, 20, 1200);
        assert_eq!(d_r.tier, FlowTier::Red);
        assert_eq!(bridge.state_label(), FlowStateLabel::Red);
        assert!(d_r.should_skip_pframe);
        assert_eq!(d_r.target_bitrate_kbps, 1500);

        // Partial ACK leaves 4 in-flight with stall < 80 -> Draining
        bridge.on_media_ack(MediaAck {
            last_decoded_seq: 6,
            decode_ms: 5,
            recv_queue_depth: 1,
        });
        let d_drain = bridge.evaluate_tick(10, 20, 1300);
        assert_eq!(bridge.state_label(), FlowStateLabel::Draining);
        assert!(d_drain.should_skip_pframe);

        // Drain completes (in_flight == 2) -> Yellow + force_idr
        bridge.on_media_ack(MediaAck {
            last_decoded_seq: 8,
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
        bridge.record_sent_video_frame_with_seq(10, 95);
        bridge.record_sent_video_frame_with_seq(15, 95);
        bridge.record_sent_video_frame_with_seq(22, 95);
        assert_eq!(bridge.in_flight_frames(), 22);

        // Single stall >= 80ms enters Red.
        let d_red = bridge.evaluate_tick(95, 20, 100);
        assert_eq!(d_red.tier, FlowTier::Red);
        assert_eq!(bridge.state_label(), FlowStateLabel::Red);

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
}
