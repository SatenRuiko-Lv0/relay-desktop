use std::collections::VecDeque;

use core_proto::{
    ExcessDelayDecision, ExcessDelayQos, ExcessDelayQosConfig, FlowConfig, FlowDecision, FlowTier,
    IdrReason, MediaAck, QualityConfig, VideoCodec,
};
use core_transport::DirectPathKind;
use serde::{Deserialize, Serialize};

use crate::error::HostError;

const MAX_TRACKED_SENT_VIDEO_FRAMES: usize = 512;
const CONTROL_RTT_FALLBACK_IDLE_MS: u64 = 1_200;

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
    /// Minimum wall-clock interval in milliseconds derived from the active adaptive FPS target.
    pub min_interval_ms: u64,
    /// High-resolution minimum interval in microseconds (eliminates integer-ms truncation jitter).
    pub min_interval_us: u64,
    /// Always `false` for reliable ordered transports (TCP/WSS/QUIC stream); encode-to-socket
    /// dequeue depth gating handles slow socket writes without breaking the P-frame chain.
    pub should_pause: bool,
}

impl PreEncodePacing {
    /// Returns the effective pacing threshold in microseconds with a bounded capture jitter
    /// margin (`min(interval / 6, 4_000 us)`) applied across **all** pacing tiers so 30/20/15 fps
    /// throttled pacing does not halve due to sub-millisecond wakeup quantization.
    pub fn effective_min_interval_us(&self, target_fps: u8) -> u64 {
        let base_us = (1_000_000u64 / target_fps.max(1) as u64).max(4_000);
        let interval_us = self.min_interval_us.max(base_us);
        let margin_us = (interval_us / 6).min(4_000);
        interval_us.saturating_sub(margin_us)
    }

    /// Millisecond companion helper matching [`Self::effective_min_interval_us`].
    pub fn effective_min_interval_ms(&self, target_fps: u8) -> u64 {
        self.effective_min_interval_us(target_fps) / 1_000
    }
}

/// Bridges `core_proto::ExcessDelayQos` with host encoder bitrate, adaptive pre-encode FPS
/// pacing, true video-only in-flight sequence tracking (`VecDeque<(wire_seq, sent_at_ms)>`),
/// forward-Media / reverse-Control RTT probing via `MEDIA_ACK`, `QUALITY_CONFIG`, and `REQUEST_IDR`.
pub struct HostFlowBridge {
    qos: ExcessDelayQos,
    state_label: FlowStateLabel,
    sent_video_frames: VecDeque<(u32, u64)>,
    last_sent_video_seq: u32,
    last_decoded_video_seq: u32,
    last_send_stall_ms: u64,
    last_now_ms: u64,
    last_media_ack_at_ms: Option<u64>,
    ewma_rtt_ms: u64,
    ewma_rtt_f64: f64,
    raw_rtt_ms: u64,
    forced_idr_count: u64,
    pending_force_idr: bool,
    quality_config: QualityConfig,
    user_quality_override: bool,
    user_ceiling_fps: Option<u8>,
    is_lan_direct: bool,
    direct_path: DirectPathKind,
}

impl HostFlowBridge {
    pub fn new(initial_cfg: FlowConfig) -> Result<Self, HostError> {
        initial_cfg.validate()?;
        let qos = ExcessDelayQos::new(ExcessDelayQosConfig {
            min_bitrate_kbps: initial_cfg.min_bitrate_kbps,
            max_bitrate_kbps: initial_cfg.max_bitrate_kbps,
            initial_bitrate_kbps: initial_cfg.initial_bitrate_kbps,
            ceiling_fps: 60,
            startup_fps: ExcessDelayQos::WAN_STARTUP_FPS,
            is_lan_direct: false,
        });
        let quality_config = QualityConfig {
            max_bitrate_kbps: initial_cfg.max_bitrate_kbps,
            min_bitrate_kbps: initial_cfg.min_bitrate_kbps,
            prefer_codec: VideoCodec::H264,
        };
        Ok(Self {
            qos,
            state_label: FlowStateLabel::Green,
            sent_video_frames: VecDeque::with_capacity(64),
            last_sent_video_seq: 0,
            last_decoded_video_seq: 0,
            last_send_stall_ms: 0,
            last_now_ms: 0,
            last_media_ack_at_ms: None,
            ewma_rtt_ms: 0,
            ewma_rtt_f64: 0.0,
            raw_rtt_ms: 0,
            forced_idr_count: 0,
            pending_force_idr: true,
            quality_config,
            user_quality_override: false,
            user_ceiling_fps: None,
            is_lan_direct: false,
            direct_path: DirectPathKind::None,
        })
    }

    pub fn ewma_rtt_ms(&self) -> u64 {
        self.ewma_rtt_ms
    }

    pub fn raw_rtt_ms(&self) -> u64 {
        self.raw_rtt_ms
    }

    pub fn baseline_rtt_ms(&self) -> u64 {
        self.qos.baseline_rtt_ms()
    }

    pub fn excess_rtt_ms(&self) -> u64 {
        self.qos.last_excess_ms()
    }

    pub fn target_fps(&self) -> u8 {
        self.qos.effective_target_fps()
    }

    pub fn state_label(&self) -> FlowStateLabel {
        self.state_label
    }

    pub fn target_bitrate_kbps(&self) -> u32 {
        self.qos.target_bitrate_kbps()
    }

    pub fn forced_idr_count(&self) -> u64 {
        self.forced_idr_count
    }

    pub fn quality_config(&self) -> QualityConfig {
        self.quality_config
    }

    /// Exact count of sent **video** frames awaiting a `MediaAck`, immune to gaps introduced by
    /// interleaved `VideoConfig` or `AudioFrame` records sharing `MediaSendCipher::next_seq`.
    pub fn in_flight_frames(&self) -> u32 {
        self.sent_video_frames.len() as u32
    }

    pub fn direct_path(&self) -> DirectPathKind {
        self.direct_path
    }

    pub fn is_direct_link(&self) -> bool {
        self.direct_path != DirectPathKind::None
    }

    pub fn has_user_ceiling_fps(&self) -> bool {
        self.user_ceiling_fps.is_some()
    }

    pub fn set_auto_ceiling_fps(&mut self, ceiling_fps: u8, immediate_lift: bool) {
        let cap = ceiling_fps.max(ExcessDelayQos::MIN_AUTO_FPS);
        self.qos.set_ceiling_fps(cap, immediate_lift);
    }

    pub fn set_ceiling_fps(&mut self, ceiling_fps: u8, immediate_lift: bool) {
        let cap = ceiling_fps.max(ExcessDelayQos::MIN_AUTO_FPS);
        if immediate_lift {
            self.user_ceiling_fps = Some(cap);
        }
        self.qos.set_ceiling_fps(cap, immediate_lift);
    }

    fn record_display_rtt(&mut self, rtt_ms: u64) {
        if rtt_ms == 0 {
            return;
        }
        self.raw_rtt_ms = rtt_ms;
        if self.ewma_rtt_f64 <= 0.0 {
            self.ewma_rtt_f64 = rtt_ms as f64;
        } else {
            self.ewma_rtt_f64 = (self.ewma_rtt_f64 * 7.0 + rtt_ms as f64) / 8.0;
        }
        self.ewma_rtt_ms = self.ewma_rtt_f64.round() as u64;
    }

    fn map_decision(&mut self, d: ExcessDelayDecision) -> FlowDecision {
        self.state_label = match d.tier {
            FlowTier::Green => FlowStateLabel::Green,
            FlowTier::Yellow => FlowStateLabel::Yellow,
            FlowTier::Red => FlowStateLabel::Red,
        };
        FlowDecision {
            tier: d.tier,
            target_bitrate_kbps: d.target_bitrate_kbps,
            should_skip_pframe: false,
            force_idr: false,
            bitrate_changed: d.bitrate_changed,
        }
    }

    /// Consumes a client `MediaAck`, clears acknowledged entries from the video-only send queue,
    /// extracts forward-`Media` → reverse-`Control` RTT from the newest acknowledged frame (zero
    /// wire changes, zero clock sync), and updates both excess-delay QoS (downsampled to `<= 1 Hz`)
    /// and the independent FPS-only decoder queue ceiling.
    pub fn on_media_ack_at(&mut self, ack: MediaAck, now_ms: u64) -> FlowDecision {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        self.last_media_ack_at_ms = Some(now_ms);
        self.qos.on_decoder_queue_depth(ack.recv_queue_depth, now_ms);

        let mut newest_sent_ms: Option<u64> = None;
        if ack.last_decoded_seq > self.last_decoded_video_seq {
            self.last_decoded_video_seq = ack.last_decoded_seq;
            while let Some(&(seq, sent_ms)) = self.sent_video_frames.front() {
                if seq <= ack.last_decoded_seq {
                    self.sent_video_frames.pop_front();
                    newest_sent_ms = Some(sent_ms);
                } else {
                    break;
                }
            }
        }

        let decision = if let Some(sent_ms) = newest_sent_ms {
            let measured_rtt = now_ms.saturating_sub(sent_ms).max(1);
            let d = self.qos.on_rtt_sample(measured_rtt, now_ms);
            if d.evaluated || self.ewma_rtt_ms == 0 {
                self.record_display_rtt(measured_rtt);
            } else {
                self.raw_rtt_ms = measured_rtt;
            }
            d
        } else {
            self.qos.snapshot()
        };
        self.map_decision(decision)
    }

    pub fn on_media_ack(&mut self, ack: MediaAck) {
        let now_ms = self.last_now_ms;
        let _ = self.on_media_ack_at(ack, now_ms);
    }

    /// Feeds a fresh unsmoothed `PING`/`PONG` RTT (`stats.last_rtt_ms`, never `stats.ewma_rtt_ms`).
    /// While active `MediaAck` samples are arriving, QoS stays driven strictly by forward-Media
    /// probes so downstream video queuing behind local TUN proxies cannot be masked by an empty
    /// Control stream.
    pub fn on_control_rtt_sample(&mut self, last_rtt_ms: u64, now_ms: u64) -> FlowDecision {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        // Only treat 0 ms as sub-millisecond RTT on LAN direct links; on WAN/Relay 0 means
        // unmeasured and clamping it to 1 ms would poison `baseline_rtt_ms` and trigger Red tier.
        if last_rtt_ms == 0 && !self.is_lan_direct {
            return self.map_decision(self.qos.snapshot());
        }
        let sample_ms = last_rtt_ms.max(1);
        let media_idle = self
            .last_media_ack_at_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= CONTROL_RTT_FALLBACK_IDLE_MS)
            && self.sent_video_frames.is_empty();
        if self.ewma_rtt_ms == 0 {
            self.record_display_rtt(sample_ms);
        }
        let decision = if media_idle {
            let d = self.qos.on_rtt_sample(sample_ms, now_ms);
            if d.evaluated {
                self.record_display_rtt(sample_ms);
            }
            d
        } else {
            self.qos.snapshot()
        };
        self.map_decision(decision)
    }

    /// Periodic timer evaluation applying progressive FPS braking only when the oldest unacked
    /// video frame has waited strictly past `2 s`. Never drops P-frames or forces IDR.
    pub fn on_periodic_tick(&mut self, now_ms: u64) -> FlowDecision {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        let oldest_unacked_ms = self
            .sent_video_frames
            .front()
            .map(|&(_, sent_ms)| now_ms.saturating_sub(sent_ms))
            .unwrap_or(0);
        let decision = self.qos.on_unacked_probe_age(oldest_unacked_ms, now_ms);
        self.map_decision(decision)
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
        // On LAN direct links, keep a healthy bitrate floor proportional to the chosen preset
        // (up to 4 Mbps) so a client sending a generic `min_bitrate_kbps = 500` alongside a
        // 15M-35M preset cannot accidentally collapse LAN throughput to sub-Mbps levels.
        let effective_min = if self.is_lan_direct {
            qc.min_bitrate_kbps
                .max((qc.max_bitrate_kbps / 4).min(4_000))
                .min(qc.max_bitrate_kbps)
        } else {
            qc.min_bitrate_kbps
        };
        self.qos
            .set_bitrate_bounds(effective_min, qc.max_bitrate_kbps)?;
        let desired = ((qc.max_bitrate_kbps as u64 * 85) / 100) as u32;
        self.qos
            .set_target_bitrate_kbps(desired.clamp(effective_min, qc.max_bitrate_kbps));
        self.sent_video_frames.clear();
        self.qos.on_media_reconfigure();
        self.state_label = FlowStateLabel::Green;
        self.quality_config = qc;
        self.user_quality_override = true;
        Ok(())
    }

    /// Clears stale pre-reconfigure in-flight video timestamps and transient stall/congestion
    /// streaks across intentional encoder/decoder resets (resolution, FPS, monitor, codec, or
    /// manual bitrate switch) so the ~150-300 ms pipeline reset never triggers fake QoS backoff.
    pub fn on_media_reconfigure(&mut self) {
        self.sent_video_frames.clear();
        self.qos.on_media_reconfigure();
        self.state_label = FlowStateLabel::Green;
    }

    /// Configures default bitrate bounds, initial target, and startup FPS cadence for LAN direct,
    /// P2P WAN (`P2pIpv6`/`P2pIpv4`), or relay (`None`) links unless the client chose a manual
    /// `QualityConfig` preset this session.
    ///
    /// Whenever the transport/path changes (e.g. LAN/P2P -> Relay fallback or Relay -> P2P upgrade),
    /// immediately resets the RTT baseline tracker and congestion streaks in `ExcessDelayQos` so
    /// stale RTT samples from the previous path never misclassify the new path (`NET-07`).
    pub fn apply_transport_profile(&mut self, is_lan_direct: bool) {
        let path = if is_lan_direct {
            DirectPathKind::LanDirect
        } else {
            DirectPathKind::None
        };
        self.apply_direct_path_profile(path);
    }

    /// Configures the active `ExcessDelayQosConfig` profile by [`DirectPathKind`]:
    /// - `DirectPathKind::LanDirect`: `lan_default(60)` (`8-35 Mbps`, 60 fps default)
    /// - `DirectPathKind::P2pIpv6 | DirectPathKind::P2pIpv4`: `p2p_wan_default(60)` (`1.5-24 Mbps`, 6 Mbps initial, 60 fps default)
    /// - `DirectPathKind::None` (relay): `wan_default(60)` (`800 kbps-16 Mbps`, 4 Mbps initial, 60 fps default)
    ///
    /// Preserves any explicit `user_ceiling_fps` (e.g. 30/90/120 fps) across path transitions.
    pub fn apply_direct_path_profile(&mut self, path: DirectPathKind) {
        let path_changed = self.direct_path != path;
        self.direct_path = path;
        let is_lan_direct = path == DirectPathKind::LanDirect;
        self.is_lan_direct = is_lan_direct;
        if path_changed {
            self.ewma_rtt_ms = 0;
            self.ewma_rtt_f64 = 0.0;
            self.raw_rtt_ms = 0;
        }
        let target_ceiling = self.user_ceiling_fps.unwrap_or(60);
        if self.user_quality_override {
            match path {
                DirectPathKind::LanDirect | DirectPathKind::P2pIpv6 | DirectPathKind::P2pIpv4 => {
                    self.qos.set_ceiling_fps(target_ceiling, true);
                }
                DirectPathKind::None => {
                    if path_changed {
                        self.qos
                            .set_ceiling_fps(target_ceiling, self.user_ceiling_fps.is_some());
                    }
                }
            }
            if path_changed {
                self.qos.on_transport_changed(is_lan_direct);
                self.state_label = FlowStateLabel::Green;
            }
            return;
        }

        let cfg = match path {
            DirectPathKind::LanDirect => ExcessDelayQosConfig::lan_default(target_ceiling),
            DirectPathKind::P2pIpv6 | DirectPathKind::P2pIpv4 => {
                ExcessDelayQosConfig::p2p_wan_default(target_ceiling)
            }
            DirectPathKind::None => ExcessDelayQosConfig::wan_default(target_ceiling),
        };
        let prev_target = self.qos.target_bitrate_kbps();
        let _ = self
            .qos
            .set_bitrate_bounds(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
        match path {
            DirectPathKind::LanDirect => {
                if prev_target < cfg.initial_bitrate_kbps {
                    self.qos.set_target_bitrate_kbps(cfg.initial_bitrate_kbps);
                }
                self.qos.set_ceiling_fps(cfg.ceiling_fps, true);
            }
            DirectPathKind::P2pIpv6 | DirectPathKind::P2pIpv4 => {
                if self.last_media_ack_at_ms.is_none()
                    || prev_target < cfg.initial_bitrate_kbps
                    || prev_target > cfg.max_bitrate_kbps
                    || path_changed
                {
                    self.qos.set_target_bitrate_kbps(cfg.initial_bitrate_kbps);
                }
                self.qos.set_ceiling_fps(cfg.ceiling_fps, true);
            }
            DirectPathKind::None => {
                if self.last_media_ack_at_ms.is_none()
                    || prev_target > cfg.max_bitrate_kbps
                    || path_changed
                {
                    self.qos.set_target_bitrate_kbps(cfg.initial_bitrate_kbps);
                }
                self.qos
                    .set_ceiling_fps(cfg.ceiling_fps, self.user_ceiling_fps.is_some());
            }
        }
        self.quality_config.min_bitrate_kbps = cfg.min_bitrate_kbps;
        self.quality_config.max_bitrate_kbps = cfg.max_bitrate_kbps;
        if path_changed {
            self.qos.on_transport_changed(is_lan_direct);
            self.state_label = FlowStateLabel::Green;
        }
    }

    /// Returns the active pre-encode pacing interval derived from [`ExcessDelayQos`].
    pub fn pre_encode_pacing(&self, target_fps: u8, _is_lan_direct: bool) -> PreEncodePacing {
        let cap = target_fps.max(1);
        let paced_fps = self.qos.effective_target_fps().min(cap).max(1) as u64;
        let min_interval_us = (1_000_000u64 / paced_fps).max(4_000);
        PreEncodePacing {
            min_interval_ms: min_interval_us / 1_000,
            min_interval_us,
            should_pause: false,
        }
    }

    pub fn record_sent_video_frame(&mut self, send_stall_ms: u64) {
        let next_seq = self.last_sent_video_seq.saturating_add(1);
        let now_ms = self.last_now_ms;
        self.record_sent_video_frame_at(next_seq, send_stall_ms, now_ms, true);
    }

    pub fn record_sent_video_frame_with_seq(&mut self, wire_seq: u32, send_stall_ms: u64) {
        let now_ms = self.last_now_ms;
        self.record_sent_video_frame_at(wire_seq, send_stall_ms, now_ms, true);
    }

    /// Records a transmitted **video** frame at monotonic `now_ms` using the exact wire `seq_id`
    /// emitted by `MediaSendCipher`.
    pub fn record_sent_video_frame_at(
        &mut self,
        wire_seq: u32,
        send_stall_ms: u64,
        now_ms: u64,
        is_dynamic: bool,
    ) {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        let seq = if wire_seq > self.last_sent_video_seq {
            wire_seq
        } else {
            self.last_sent_video_seq.saturating_add(1)
        };
        self.last_sent_video_seq = seq;
        self.last_send_stall_ms = send_stall_ms;
        if self.sent_video_frames.len() >= MAX_TRACKED_SENT_VIDEO_FRAMES {
            self.sent_video_frames.pop_front();
        }
        self.sent_video_frames.push_back((seq, now_ms));
        if is_dynamic {
            self.qos.record_dynamic_frame();
        }
    }

    pub fn last_send_stall_ms(&self) -> u64 {
        self.last_send_stall_ms
    }

    /// Applies a capped read-only live home preview QoS profile (`250..=max_kbps`, `5..=24 fps`).
    pub fn apply_preview_profile(&mut self, max_bitrate_kbps: u32, target_fps: u8) {
        let max_br = max_bitrate_kbps.clamp(400, 2_500);
        let min_br = 250.min(max_br);
        let init_br = ((max_br as u64 * 2) / 3) as u32;
        let fps = target_fps.clamp(5, 24);
        let _ = self.qos.set_bitrate_bounds(min_br, max_br);
        self.qos.set_target_bitrate_kbps(init_br.clamp(min_br, max_br));
        self.qos.set_ceiling_fps(fps, true);
        self.sent_video_frames.clear();
        self.qos.on_media_reconfigure();
        self.state_label = FlowStateLabel::Green;
        self.quality_config.min_bitrate_kbps = min_br;
        self.quality_config.max_bitrate_kbps = max_br;
        self.user_quality_override = false;
        self.user_ceiling_fps = None;
    }

    /// Clears manual quality/FPS overrides so the next `apply_direct_path_profile` restores full defaults.
    pub fn clear_user_override(&mut self) {
        self.user_quality_override = false;
        self.user_ceiling_fps = None;
    }

    /// Transitions smoothly out of a capped live preview session into full Interactive streaming,
    /// lifting target bitrate and FPS ceiling immediately without stalling on stale preview bounds.
    pub fn exit_preview_to_interactive(&mut self, path: DirectPathKind, target_fps: u8) {
        self.user_quality_override = false;
        self.user_ceiling_fps = None;
        self.direct_path = path;
        let is_lan = matches!(path, DirectPathKind::LanDirect);
        self.is_lan_direct = is_lan;
        let fps = target_fps.max(1);
        let cfg = match path {
            DirectPathKind::LanDirect => ExcessDelayQosConfig::lan_default(fps),
            DirectPathKind::P2pIpv6 | DirectPathKind::P2pIpv4 => {
                ExcessDelayQosConfig::p2p_wan_default(fps)
            }
            DirectPathKind::None => ExcessDelayQosConfig::wan_default(fps),
        };
        let _ = self
            .qos
            .set_bitrate_bounds(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
        self.qos.set_target_bitrate_kbps(
            cfg.initial_bitrate_kbps
                .clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps),
        );
        let eff_ceiling = match path {
            DirectPathKind::None => cfg.ceiling_fps.min(fps.max(1)),
            _ => fps.max(cfg.ceiling_fps),
        };
        self.qos.set_ceiling_fps(eff_ceiling, true);
        self.quality_config.min_bitrate_kbps = cfg.min_bitrate_kbps;
        self.quality_config.max_bitrate_kbps = cfg.max_bitrate_kbps;
        self.sent_video_frames.clear();
        self.last_media_ack_at_ms = None;
        self.qos.on_transport_changed(is_lan);
        self.qos.on_media_reconfigure();
        self.state_label = FlowStateLabel::Green;
    }

    /// Resets per-session queues, baseline RTT, and QoS state cleanly for a new connection.
    pub fn reset_for_new_session(&mut self) {
        let wan = ExcessDelayQosConfig::wan_default(60);
        self.qos = ExcessDelayQos::new(wan);
        self.quality_config = QualityConfig {
            max_bitrate_kbps: wan.max_bitrate_kbps,
            min_bitrate_kbps: wan.min_bitrate_kbps,
            prefer_codec: self.quality_config.prefer_codec,
        };
        self.user_quality_override = false;
        self.user_ceiling_fps = None;
        self.is_lan_direct = false;
        self.direct_path = DirectPathKind::None;
        self.sent_video_frames.clear();
        self.last_sent_video_seq = 0;
        self.last_decoded_video_seq = 0;
        self.last_send_stall_ms = 0;
        self.last_now_ms = 0;
        self.last_media_ack_at_ms = None;
        self.ewma_rtt_ms = 0;
        self.ewma_rtt_f64 = 0.0;
        self.raw_rtt_ms = 0;
        self.pending_force_idr = true;
        self.state_label = FlowStateLabel::Green;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_only_in_flight_ignores_non_video_sequence_gaps() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.apply_transport_profile(false);

        // Interleaved VideoConfig / AudioFrame records advance wire_seq arbitrarily (10, 15, 22, 100).
        bridge.record_sent_video_frame_at(10, 0, 100, true);
        bridge.record_sent_video_frame_at(15, 0, 133, true);
        bridge.record_sent_video_frame_at(22, 0, 166, true);
        bridge.record_sent_video_frame_at(100, 0, 200, true);
        assert_eq!(bridge.in_flight_frames(), 4);

        let d = bridge.on_media_ack_at(
            MediaAck {
                last_decoded_seq: 22,
                decode_ms: 4,
                recv_queue_depth: 0,
            },
            466,
        );
        assert_eq!(bridge.in_flight_frames(), 1);
        assert_eq!(bridge.raw_rtt_ms(), 300);
        assert!(!d.should_skip_pframe);
        assert!(!d.force_idr);
    }

    #[test]
    fn periodic_proxy_spikes_do_not_lock_wan_to_800kbps_and_ramp_fps() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.reset_for_new_session();
        bridge.apply_transport_profile(false);
        assert_eq!(bridge.target_bitrate_kbps(), 4_000);
        assert_eq!(bridge.target_fps(), 30);

        let rtts = [148u64, 152, 144, 486];
        let mut seq = 1u32;
        for step in 0..32u64 {
            let base_t = step * 1_050;
            for f in 0..10u64 {
                bridge.record_sent_video_frame_at(seq, 0, base_t + f * 33, true);
                seq += 3; // simulate interleaved non-video seqs
            }
            let last_seq = seq - 3;
            let sent_t = base_t + 9 * 33;
            let rtt = rtts[(step as usize) % rtts.len()];
            let d = bridge.on_media_ack_at(
                MediaAck {
                    last_decoded_seq: last_seq,
                    decode_ms: 3,
                    recv_queue_depth: 0,
                },
                sent_t + rtt,
            );
            assert!(!d.should_skip_pframe);
            assert!(!d.force_idr);
            assert!(
                d.target_bitrate_kbps >= 4_000,
                "step {step} collapsed bitrate to {}",
                d.target_bitrate_kbps
            );
        }
        assert_eq!(bridge.target_fps(), 60);
        assert!(bridge.target_bitrate_kbps() > 4_000);
    }

    #[test]
    fn sustained_congestion_and_stall_brake_never_skip_pframe_or_force_idr() {
        let mut bridge = HostFlowBridge::new(FlowConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 12_000,
            initial_bitrate_kbps: 3_000,
            ..FlowConfig::default()
        })
        .unwrap();
        bridge.set_ceiling_fps(30, true);

        let mut seq = 1u32;
        for (idx, rtt) in [150u64, 150, 450, 460, 470].into_iter().enumerate() {
            let sent = (idx as u64) * 1_100;
            bridge.record_sent_video_frame_at(seq, 0, sent, true);
            let d = bridge.on_media_ack_at(
                MediaAck {
                    last_decoded_seq: seq,
                    decode_ms: 4,
                    recv_queue_depth: 1,
                },
                sent + rtt,
            );
            assert!(!d.should_skip_pframe);
            assert!(!d.force_idr);
            seq += 1;
        }
        assert!(bridge.target_bitrate_kbps() < 3_000);
        assert!(bridge.target_fps() < 30);

        // Unacked frame older than 2s invokes FPS brake without pausing P-frames.
        bridge.record_sent_video_frame_at(seq, 0, 6_000, true);
        let d_stall = bridge.on_periodic_tick(8_500);
        assert!(!d_stall.should_skip_pframe);
        assert!(!d_stall.force_idr);
        assert!(bridge.target_fps() <= 15);
    }

    #[test]
    fn pacing_applies_jitter_margin_at_throttled_30fps() {
        let p = PreEncodePacing {
            min_interval_ms: 33,
            min_interval_us: 33_333,
            should_pause: false,
        };
        assert_eq!(p.effective_min_interval_us(60), 29_333);
        assert!(32_900 >= p.effective_min_interval_us(60));
    }

    #[test]
    fn transport_profile_and_manual_override() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.apply_transport_profile(true);
        assert_eq!(bridge.target_bitrate_kbps(), 16_000);
        assert_eq!(bridge.target_fps(), 60);

        bridge
            .apply_quality_config(QualityConfig {
                min_bitrate_kbps: 1_000,
                max_bitrate_kbps: 4_000,
                prefer_codec: VideoCodec::H264,
            })
            .unwrap();
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 4_000);
        bridge.apply_transport_profile(true);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 4_000);

        bridge.reset_for_new_session();
        bridge.apply_transport_profile(false);
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 800);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 16_000);
        assert_eq!(bridge.target_bitrate_kbps(), 4_000);
        assert_eq!(bridge.target_fps(), 30);
    }

    #[test]
    fn direct_path_profile_distinguishes_relay_p2p_wan_and_lan() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();

        // 1. Relay default (DirectPathKind::None)
        bridge.apply_direct_path_profile(DirectPathKind::None);
        assert_eq!(bridge.direct_path(), DirectPathKind::None);
        assert!(!bridge.is_direct_link());
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 800);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 16_000);
        assert_eq!(bridge.target_bitrate_kbps(), 4_000);
        assert_eq!(bridge.target_fps(), 30);
        bridge.on_control_rtt_sample(160, 1_000);
        assert_eq!(bridge.baseline_rtt_ms(), 160);

        // 2. Relay -> P2P IPv6 WAN direct (1.5-24 Mbps, 60fps ceiling, RTT baseline reset)
        bridge.apply_direct_path_profile(DirectPathKind::P2pIpv6);
        assert_eq!(bridge.direct_path(), DirectPathKind::P2pIpv6);
        assert!(bridge.is_direct_link());
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 1_500);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 24_000);
        assert_eq!(bridge.target_bitrate_kbps(), 6_000);
        bridge.on_control_rtt_sample(45, 2_000);
        assert_eq!(bridge.baseline_rtt_ms(), 45);

        // 3. P2P IPv6 -> P2P IPv4 retains 1.5-24 Mbps bounds and resets RTT baseline
        bridge.apply_direct_path_profile(DirectPathKind::P2pIpv4);
        assert_eq!(bridge.direct_path(), DirectPathKind::P2pIpv4);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 24_000);
        assert_eq!(bridge.baseline_rtt_ms(), 0);

        // 4. P2P WAN -> LAN direct (8-35 Mbps, 60fps)
        bridge.apply_direct_path_profile(DirectPathKind::LanDirect);
        assert_eq!(bridge.direct_path(), DirectPathKind::LanDirect);
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 8_000);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 35_000);
        assert_eq!(bridge.target_bitrate_kbps(), 16_000);
        assert_eq!(bridge.target_fps(), 60);

        // 5. Fallback LAN -> Relay restores 800-16000 kbps WAN profile cleanly
        bridge.apply_direct_path_profile(DirectPathKind::None);
        assert_eq!(bridge.quality_config().min_bitrate_kbps, 800);
        assert_eq!(bridge.quality_config().max_bitrate_kbps, 16_000);
        assert_eq!(bridge.target_bitrate_kbps(), 4_000);
    }

    #[test]
    fn media_reconfigure_and_lan_quality_preset_never_collapse_fps_or_bitrate() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.apply_direct_path_profile(DirectPathKind::LanDirect);
        assert_eq!(bridge.target_bitrate_kbps(), 16_000);
        assert_eq!(bridge.target_fps(), 60);

        // Seed healthy 10ms LAN baseline RTT and record an in-flight frame right before switch.
        bridge.record_sent_video_frame_at(1, 0, 1_000, true);
        bridge.on_media_ack_at(
            MediaAck {
                last_decoded_seq: 1,
                decode_ms: 2,
                recv_queue_depth: 0,
            },
            1_010,
        );
        bridge.record_sent_video_frame_at(2, 0, 1_020, true);
        assert_eq!(bridge.in_flight_frames(), 1);

        // Resolution/FPS/monitor switch invokes `on_media_reconfigure()`: clears stale in-flight
        // frame so a >2s periodic tick never trips fake `on_unacked_probe_age` FPS collapse!
        bridge.on_media_reconfigure();
        assert_eq!(bridge.in_flight_frames(), 0);
        let d_tick = bridge.on_periodic_tick(4_500);
        assert_eq!(bridge.target_fps(), 60);
        assert_eq!(d_tick.tier, FlowTier::Green);

        // Manual QualityConfig preset on LAN with generic 500k min must keep healthy LAN floor
        // and move target bitrate immediately both down and up.
        bridge
            .apply_quality_config(QualityConfig {
                min_bitrate_kbps: 500,
                max_bitrate_kbps: 15_000,
                prefer_codec: VideoCodec::H264,
            })
            .unwrap();
        assert_eq!(bridge.target_bitrate_kbps(), 12_750);

        bridge
            .apply_quality_config(QualityConfig {
                min_bitrate_kbps: 500,
                max_bitrate_kbps: 2_000,
                prefer_codec: VideoCodec::H264,
            })
            .unwrap();
        assert_eq!(bridge.target_bitrate_kbps(), 1_700);

        bridge
            .apply_quality_config(QualityConfig {
                min_bitrate_kbps: 500,
                max_bitrate_kbps: 25_000,
                prefer_codec: VideoCodec::H264,
            })
            .unwrap();
        assert_eq!(bridge.target_bitrate_kbps(), 21_250);
        assert_eq!(bridge.target_fps(), 60);
    }

    #[test]
    fn user_ceiling_fps_survives_path_transitions_and_wan_defaults_to_60() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.apply_direct_path_profile(DirectPathKind::None);
        // WAN Relay starts at 30fps and climbs to 60fps default ceiling.
        assert_eq!(bridge.target_fps(), 30);
        for i in 0..4u64 {
            bridge.on_control_rtt_sample(120, i * 1_100);
        }
        assert_eq!(bridge.target_fps(), 60);

        bridge.set_ceiling_fps(120, true);
        assert_eq!(bridge.target_fps(), 120);

        bridge.apply_direct_path_profile(DirectPathKind::LanDirect);
        assert_eq!(bridge.target_fps(), 120);
        bridge
            .apply_quality_config(QualityConfig {
                min_bitrate_kbps: 2_000,
                max_bitrate_kbps: 25_000,
                prefer_codec: VideoCodec::H264,
            })
            .unwrap();
        bridge.apply_direct_path_profile(DirectPathKind::P2pIpv6);
        assert_eq!(bridge.target_fps(), 120);
        bridge.apply_direct_path_profile(DirectPathKind::None);
        assert_eq!(bridge.target_fps(), 120);
    }

    #[test]
    fn exit_preview_to_interactive_lifts_wan_bitrate_and_fps_immediately() {
        let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
        bridge.apply_preview_profile(900, 12);
        assert!(bridge.target_bitrate_kbps() <= 900);
        let _ = bridge.on_media_ack_at(
            MediaAck {
                last_decoded_seq: 1,
                decode_ms: 4,
                recv_queue_depth: 0,
            },
            100,
        );
        bridge.exit_preview_to_interactive(DirectPathKind::None, 60);
        assert!(
            bridge.target_bitrate_kbps() >= 4_000,
            "expected WAN startup bitrate >= 4000 kbps, got {}",
            bridge.target_bitrate_kbps()
        );
        assert!(
            bridge.target_fps() >= 30,
            "expected WAN interactive startup FPS >= 30, got {}",
            bridge.target_fps()
        );
    }

    #[test]
    fn sub_ms_control_rtt_sample_clamps_to_1ms_on_lan_and_is_ignored_on_wan() {
        let mut wan = HostFlowBridge::new(FlowConfig::default()).unwrap();
        wan.apply_direct_path_profile(DirectPathKind::None);
        wan.on_control_rtt_sample(0, 1_000);
        assert_eq!(wan.raw_rtt_ms(), 0);
        assert_eq!(wan.ewma_rtt_ms(), 0);
        assert_eq!(wan.baseline_rtt_ms(), 0);

        let mut lan = HostFlowBridge::new(FlowConfig::default()).unwrap();
        lan.apply_direct_path_profile(DirectPathKind::LanDirect);
        lan.on_control_rtt_sample(0, 1_000);
        assert_eq!(lan.raw_rtt_ms(), 1);
        assert_eq!(lan.ewma_rtt_ms(), 1);
        assert_eq!(lan.baseline_rtt_ms(), 1);
    }
}
