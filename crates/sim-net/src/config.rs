use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_QUEUE_BYTES: usize = 256 * 1024;
pub const MAX_RTT_MS: f64 = 60_000.0;
pub const MAX_JITTER_MS: f64 = 60_000.0;
pub const MAX_CUT_DURATION_S: f64 = 86_400.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HopConfig {
    #[serde(default = "default_hop_name")]
    pub name: String,
    #[serde(default)]
    pub rtt_ms: f64,
    #[serde(default)]
    pub jitter_ms: f64,
    #[serde(default)]
    pub bandwidth_kbps: u64,
    #[serde(default)]
    pub loss_pct: f64,
    #[serde(default)]
    pub udp_block: bool,
    #[serde(default)]
    pub link_cut: bool,
    #[serde(default = "default_max_queue_bytes")]
    pub max_queue_bytes: usize,
    #[serde(default)]
    pub spike_prob_pct: f32,
    #[serde(default)]
    pub spike_rtt_ms: u64,
    #[serde(default)]
    pub spike_duration_ms: u64,
    #[serde(default)]
    pub reorder_pct: f32,
    #[serde(default)]
    pub tcp_fakeip_syn_ack_ms: u64,
    #[serde(default)]
    pub tcp_cold_handshake_stall_ms: u64,
    /// Optional UDP MTU ceiling (`0` = unlimited); datagrams larger than this are dropped.
    #[serde(default)]
    pub max_mtu_bytes: usize,
    /// Gilbert-Elliott good->bad burst-loss entry probability (`0..=100`, `0` = disabled).
    #[serde(default)]
    pub burst_loss_enter_pct: f32,
    /// Gilbert-Elliott bad->good burst-loss recovery probability (`0..=100`, default `25`).
    #[serde(default)]
    pub burst_loss_exit_pct: f32,
}

fn default_hop_name() -> String {
    "hop-0".to_string()
}

fn default_max_queue_bytes() -> usize {
    DEFAULT_MAX_QUEUE_BYTES
}

impl Default for HopConfig {
    fn default() -> Self {
        Self {
            name: default_hop_name(),
            rtt_ms: 0.0,
            jitter_ms: 0.0,
            bandwidth_kbps: 0,
            loss_pct: 0.0,
            udp_block: false,
            link_cut: false,
            max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
            spike_prob_pct: 0.0,
            spike_rtt_ms: 0,
            spike_duration_ms: 0,
            reorder_pct: 0.0,
            tcp_fakeip_syn_ack_ms: 0,
            tcp_cold_handshake_stall_ms: 0,
            max_mtu_bytes: 0,
            burst_loss_enter_pct: 0.0,
            burst_loss_exit_pct: 0.0,
        }
    }
}

impl HopConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.rtt_ms.is_finite() || !(0.0..=MAX_RTT_MS).contains(&self.rtt_ms) {
            anyhow::bail!(
                "rtt_ms must be finite and in 0.0..={MAX_RTT_MS} (got {})",
                self.rtt_ms
            );
        }
        if !self.jitter_ms.is_finite() || !(0.0..=MAX_JITTER_MS).contains(&self.jitter_ms) {
            anyhow::bail!(
                "jitter_ms must be finite and in 0.0..={MAX_JITTER_MS} (got {})",
                self.jitter_ms
            );
        }
        if !self.loss_pct.is_finite() || !(0.0..=100.0).contains(&self.loss_pct) {
            anyhow::bail!(
                "loss_pct must be finite and in 0.0..=100.0 (got {})",
                self.loss_pct
            );
        }
        if self.max_queue_bytes == 0 {
            anyhow::bail!("max_queue_bytes must be > 0");
        }
        if !self.spike_prob_pct.is_finite() || !(0.0..=100.0).contains(&self.spike_prob_pct) {
            anyhow::bail!(
                "spike_prob_pct must be finite and in 0.0..=100.0 (got {})",
                self.spike_prob_pct
            );
        }
        let max_rtt_u64 = MAX_RTT_MS as u64;
        if self.spike_rtt_ms > max_rtt_u64 {
            anyhow::bail!(
                "spike_rtt_ms must be <= {max_rtt_u64} (got {})",
                self.spike_rtt_ms
            );
        }
        if self.spike_duration_ms > max_rtt_u64 {
            anyhow::bail!(
                "spike_duration_ms must be <= {max_rtt_u64} (got {})",
                self.spike_duration_ms
            );
        }
        if !self.reorder_pct.is_finite() || !(0.0..=100.0).contains(&self.reorder_pct) {
            anyhow::bail!(
                "reorder_pct must be finite and in 0.0..=100.0 (got {})",
                self.reorder_pct
            );
        }
        if self.tcp_fakeip_syn_ack_ms > max_rtt_u64 {
            anyhow::bail!(
                "tcp_fakeip_syn_ack_ms must be <= {max_rtt_u64} (got {})",
                self.tcp_fakeip_syn_ack_ms
            );
        }
        if self.tcp_cold_handshake_stall_ms > max_rtt_u64 {
            anyhow::bail!(
                "tcp_cold_handshake_stall_ms must be <= {max_rtt_u64} (got {})",
                self.tcp_cold_handshake_stall_ms
            );
        }
        if !self.burst_loss_enter_pct.is_finite()
            || !(0.0..=100.0).contains(&self.burst_loss_enter_pct)
        {
            anyhow::bail!(
                "burst_loss_enter_pct must be finite and in 0.0..=100.0 (got {})",
                self.burst_loss_enter_pct
            );
        }
        if !self.burst_loss_exit_pct.is_finite()
            || !(0.0..=100.0).contains(&self.burst_loss_exit_pct)
        {
            anyhow::bail!(
                "burst_loss_exit_pct must be finite and in 0.0..=100.0 (got {})",
                self.burst_loss_exit_pct
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegConfig {
    pub tcp_listen: SocketAddr,
    pub tcp_upstream: SocketAddr,
    pub udp_listen: SocketAddr,
    pub udp_upstream: SocketAddr,
    #[serde(default = "default_hops")]
    pub hops: Vec<HopConfig>,
}

fn default_hops() -> Vec<HopConfig> {
    vec![HopConfig::default()]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegSummary {
    pub tcp_listen: SocketAddr,
    pub tcp_upstream: SocketAddr,
    pub udp_listen: SocketAddr,
    pub udp_upstream: SocketAddr,
    pub rtt_ms: f64,
    pub jitter_ms: f64,
    pub bandwidth_kbps: u64,
    pub loss_pct: f64,
    pub udp_block: bool,
    pub link_cut: bool,
    pub spike_prob_pct: f32,
    pub spike_rtt_ms: u64,
    pub spike_duration_ms: u64,
    pub reorder_pct: f32,
    pub tcp_fakeip_syn_ack_ms: u64,
    pub tcp_cold_handshake_stall_ms: u64,
    pub hops: Vec<HopConfig>,
}

impl LegConfig {
    pub fn validate(&self) -> Result<()> {
        if self.hops.is_empty() {
            anyhow::bail!("leg must contain at least 1 hop");
        }
        for hop in &self.hops {
            hop.validate()?;
        }
        Ok(())
    }

    pub fn summary(&self) -> LegSummary {
        let rtt_ms: f64 = self.hops.iter().map(|h| h.rtt_ms).sum();
        let jitter_ms: f64 = self.hops.iter().map(|h| h.jitter_ms).sum();
        let bandwidth_kbps = self
            .hops
            .iter()
            .filter(|h| h.bandwidth_kbps > 0)
            .map(|h| h.bandwidth_kbps)
            .min()
            .unwrap_or(0);
        let pass_prob: f64 = self
            .hops
            .iter()
            .map(|h| 1.0 - (h.loss_pct / 100.0))
            .product();
        let loss_pct = ((1.0 - pass_prob) * 100.0).clamp(0.0, 100.0);
        let udp_block = self.hops.iter().any(|h| h.udp_block);
        let link_cut = self.hops.iter().any(|h| h.link_cut);
        let spike_pass: f64 = self
            .hops
            .iter()
            .map(|h| 1.0 - (h.spike_prob_pct as f64 / 100.0))
            .product();
        let spike_prob_pct = ((1.0 - spike_pass) * 100.0).clamp(0.0, 100.0) as f32;
        let spike_rtt_ms = self.hops.iter().map(|h| h.spike_rtt_ms).max().unwrap_or(0);
        let spike_duration_ms = self
            .hops
            .iter()
            .map(|h| h.spike_duration_ms)
            .max()
            .unwrap_or(0);
        let reorder_pass: f64 = self
            .hops
            .iter()
            .map(|h| 1.0 - (h.reorder_pct as f64 / 100.0))
            .product();
        let reorder_pct = ((1.0 - reorder_pass) * 100.0).clamp(0.0, 100.0) as f32;
        let tcp_fakeip_syn_ack_ms = self.hops.iter().map(|h| h.tcp_fakeip_syn_ack_ms).sum();
        let tcp_cold_handshake_stall_ms = self
            .hops
            .iter()
            .map(|h| h.tcp_cold_handshake_stall_ms)
            .sum();
        LegSummary {
            tcp_listen: self.tcp_listen,
            tcp_upstream: self.tcp_upstream,
            udp_listen: self.udp_listen,
            udp_upstream: self.udp_upstream,
            rtt_ms,
            jitter_ms,
            bandwidth_kbps,
            loss_pct,
            udp_block,
            link_cut,
            spike_prob_pct,
            spike_rtt_ms,
            spike_duration_ms,
            reorder_pct,
            tcp_fakeip_syn_ack_ms,
            tcp_cold_handshake_stall_ms,
            hops: self.hops.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SimNetConfig {
    pub ctrl_listen: SocketAddr,
    pub legs: BTreeMap<String, LegConfig>,
}

impl SimNetConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read sim-net config {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML sim-net config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.legs.is_empty() {
            anyhow::bail!("sim-net config must define at least one leg");
        }
        for (name, leg) in &self.legs {
            leg.validate()
                .with_context(|| format!("invalid configuration in leg '{name}'"))?;
        }
        Ok(())
    }

    pub fn from_preset(
        preset: &str,
        leg_a_listen: SocketAddr,
        leg_b_listen: SocketAddr,
        upstream_wss: SocketAddr,
        upstream_quic: SocketAddr,
        ctrl_listen: SocketAddr,
    ) -> Result<Self> {
        let leg_a_udp_listen = SocketAddr::new(
            leg_a_listen.ip(),
            leg_a_listen.port().checked_add(1).context("leg_a udp port overflow")?,
        );
        let leg_b_udp_listen = SocketAddr::new(
            leg_b_listen.ip(),
            leg_b_listen.port().checked_add(1).context("leg_b udp port overflow")?,
        );

        let mut legs = BTreeMap::new();
        legs.insert(
            "leg_a".to_string(),
            LegConfig {
                tcp_listen: leg_a_listen,
                tcp_upstream: upstream_wss,
                udp_listen: leg_a_udp_listen,
                udp_upstream: upstream_quic,
                hops: vec![HopConfig::default()],
            },
        );
        legs.insert(
            "leg_b".to_string(),
            LegConfig {
                tcp_listen: leg_b_listen,
                tcp_upstream: upstream_wss,
                udp_listen: leg_b_udp_listen,
                udp_upstream: upstream_quic,
                hops: vec![HopConfig::default()],
            },
        );

        let mut cfg = Self { ctrl_listen, legs };
        cfg.apply_preset(preset)?;
        Ok(cfg)
    }

    pub fn default_clean(upstream_wss: SocketAddr, upstream_quic: SocketAddr) -> Self {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Self::from_preset(
            "clean",
            SocketAddr::new(lo, 19443),
            SocketAddr::new(lo, 19445),
            upstream_wss,
            upstream_quic,
            SocketAddr::new(lo, 19450),
        )
        .expect("default clean preset valid")
    }

    pub fn apply_preset(&mut self, preset: &str) -> Result<()> {
        match preset {
            "clean" => {
                for leg in self.legs.values_mut() {
                    leg.hops = vec![HopConfig {
                        name: "clean".to_string(),
                        ..HopConfig::default()
                    }];
                }
            }
            "jp_hairpin" => {
                for (idx, leg) in self.legs.values_mut().enumerate() {
                    leg.hops = vec![HopConfig {
                        name: format!("jp-hairpin-{idx}"),
                        rtt_ms: 35.0,
                        jitter_ms: 8.0,
                        bandwidth_kbps: 50_000,
                        loss_pct: 0.0,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        ..HopConfig::default()
                    }];
                }
            }
            "tw_jp_us" => {
                if let Some(leg_a) = self.legs.get_mut("leg_a") {
                    leg_a.hops = vec![HopConfig {
                        name: "tw-to-jp".to_string(),
                        rtt_ms: 45.0,
                        jitter_ms: 12.0,
                        bandwidth_kbps: 10_000,
                        loss_pct: 0.5,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        ..HopConfig::default()
                    }];
                }
                if let Some(leg_b) = self.legs.get_mut("leg_b") {
                    // 2-hop chain modeling US -> JP bridge summing to ~130ms RTT, 20ms jitter, 8000 kbps, ~1% loss
                    leg_b.hops = vec![
                        HopConfig {
                            name: "us-edge".to_string(),
                            rtt_ms: 90.0,
                            jitter_ms: 12.0,
                            bandwidth_kbps: 8_000,
                            loss_pct: 0.6,
                            udp_block: false,
                            link_cut: false,
                            max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                            ..HopConfig::default()
                        },
                        HopConfig {
                            name: "jp-bridge".to_string(),
                            rtt_ms: 40.0,
                            jitter_ms: 8.0,
                            bandwidth_kbps: 8_000,
                            loss_pct: 0.4024,
                            udp_block: false,
                            link_cut: false,
                            max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                            ..HopConfig::default()
                        },
                    ];
                }
            }
            "cellular_weak" => {
                let target_leg = if self.legs.contains_key("leg_b") {
                    self.legs.get_mut("leg_b")
                } else {
                    self.legs.values_mut().next()
                };
                if let Some(leg) = target_leg {
                    leg.hops = vec![HopConfig {
                        name: "cellular-weak".to_string(),
                        rtt_ms: 120.0,
                        jitter_ms: 30.0,
                        bandwidth_kbps: 2_000,
                        loss_pct: 3.0,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        ..HopConfig::default()
                    }];
                }
            }
            "dual_jp_proxy" => {
                if let Some(leg_a) = self.legs.get_mut("leg_a") {
                    leg_a.hops = vec![HopConfig {
                        name: "softbank-dual-jp-proxy".to_string(),
                        rtt_ms: 160.0,
                        jitter_ms: 24.0,
                        bandwidth_kbps: 18_000,
                        loss_pct: 0.4,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        spike_prob_pct: 8.0,
                        spike_rtt_ms: 515,
                        spike_duration_ms: 450,
                        reorder_pct: 1.5,
                        tcp_fakeip_syn_ack_ms: 11,
                        tcp_cold_handshake_stall_ms: 2_400,
                        ..HopConfig::default()
                    }];
                }
                if let Some(leg_b) = self.legs.get_mut("leg_b") {
                    leg_b.hops = vec![HopConfig {
                        name: "jp-vps-to-host".to_string(),
                        rtt_ms: 35.0,
                        jitter_ms: 8.0,
                        bandwidth_kbps: 50_000,
                        loss_pct: 0.1,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        spike_prob_pct: 2.0,
                        spike_rtt_ms: 140,
                        spike_duration_ms: 200,
                        reorder_pct: 0.0,
                        tcp_fakeip_syn_ack_ms: 0,
                        tcp_cold_handshake_stall_ms: 0,
                        ..HopConfig::default()
                    }];
                }
            }
            "softbank_spike_heavy" => {
                if let Some(leg_a) = self.legs.get_mut("leg_a") {
                    leg_a.hops = vec![HopConfig {
                        name: "softbank-spike-heavy".to_string(),
                        rtt_ms: 165.0,
                        jitter_ms: 32.0,
                        bandwidth_kbps: 12_000,
                        loss_pct: 1.5,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        spike_prob_pct: 15.0,
                        spike_rtt_ms: 530,
                        spike_duration_ms: 500,
                        reorder_pct: 4.0,
                        tcp_fakeip_syn_ack_ms: 14,
                        tcp_cold_handshake_stall_ms: 2_800,
                        ..HopConfig::default()
                    }];
                }
                if let Some(leg_b) = self.legs.get_mut("leg_b") {
                    leg_b.hops = vec![HopConfig {
                        name: "jp-vps-to-host-heavy".to_string(),
                        rtt_ms: 40.0,
                        jitter_ms: 10.0,
                        bandwidth_kbps: 40_000,
                        loss_pct: 0.2,
                        udp_block: false,
                        link_cut: false,
                        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
                        spike_prob_pct: 3.0,
                        spike_rtt_ms: 160,
                        spike_duration_ms: 250,
                        reorder_pct: 0.0,
                        tcp_fakeip_syn_ack_ms: 0,
                        tcp_cold_handshake_stall_ms: 0,
                        ..HopConfig::default()
                    }];
                }
            }
            other => {
                anyhow::bail!("unknown preset '{other}'");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_config_backward_compat_deserialization() {
        let minimal_json = r#"{"name":"legacy","rtt_ms":42.0,"jitter_ms":5.0,"bandwidth_kbps":8000,"loss_pct":0.5}"#;
        let hop: HopConfig = serde_json::from_str(minimal_json).unwrap();
        assert_eq!(hop.name, "legacy");
        assert_eq!(hop.spike_prob_pct, 0.0);
        assert_eq!(hop.spike_rtt_ms, 0);
        assert_eq!(hop.spike_duration_ms, 0);
        assert_eq!(hop.reorder_pct, 0.0);
        assert_eq!(hop.tcp_fakeip_syn_ack_ms, 0);
        assert_eq!(hop.tcp_cold_handshake_stall_ms, 0);
        hop.validate().unwrap();
    }

    #[test]
    fn hop_config_validate_rejects_invalid_new_fields() {
        let invalid_cases = [
            HopConfig {
                spike_prob_pct: -0.1,
                ..HopConfig::default()
            },
            HopConfig {
                spike_prob_pct: 100.1,
                ..HopConfig::default()
            },
            HopConfig {
                spike_prob_pct: f32::NAN,
                ..HopConfig::default()
            },
            HopConfig {
                spike_rtt_ms: MAX_RTT_MS as u64 + 1,
                ..HopConfig::default()
            },
            HopConfig {
                spike_duration_ms: MAX_RTT_MS as u64 + 1,
                ..HopConfig::default()
            },
            HopConfig {
                reorder_pct: -1.0,
                ..HopConfig::default()
            },
            HopConfig {
                reorder_pct: 101.0,
                ..HopConfig::default()
            },
            HopConfig {
                reorder_pct: f32::INFINITY,
                ..HopConfig::default()
            },
            HopConfig {
                tcp_fakeip_syn_ack_ms: MAX_RTT_MS as u64 + 1,
                ..HopConfig::default()
            },
            HopConfig {
                tcp_cold_handshake_stall_ms: MAX_RTT_MS as u64 + 1,
                ..HopConfig::default()
            },
        ];
        for cfg in invalid_cases {
            assert!(cfg.validate().is_err(), "expected validation error for {cfg:?}");
        }
    }

    #[test]
    fn dual_jp_proxy_and_softbank_presets_validate() {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let a = SocketAddr::new(lo, 19443);
        let b = SocketAddr::new(lo, 19445);
        let uw = SocketAddr::new(lo, 9443);
        let uq = SocketAddr::new(lo, 9444);
        let ctrl = SocketAddr::new(lo, 19450);

        let dual = SimNetConfig::from_preset("dual_jp_proxy", a, b, uw, uq, ctrl).unwrap();
        dual.validate().unwrap();
        let sum_a = dual.legs["leg_a"].summary();
        assert_eq!(sum_a.rtt_ms, 160.0);
        assert_eq!(sum_a.spike_prob_pct, 8.0);
        assert_eq!(sum_a.spike_rtt_ms, 515);
        assert_eq!(sum_a.spike_duration_ms, 450);
        assert_eq!(sum_a.reorder_pct, 1.5);
        assert_eq!(sum_a.tcp_fakeip_syn_ack_ms, 11);
        assert_eq!(sum_a.tcp_cold_handshake_stall_ms, 2400);
        let sum_b = dual.legs["leg_b"].summary();
        assert_eq!(sum_b.rtt_ms, 35.0);
        assert_eq!(sum_b.spike_rtt_ms, 140);

        let heavy = SimNetConfig::from_preset("softbank_spike_heavy", a, b, uw, uq, ctrl).unwrap();
        heavy.validate().unwrap();
        let h_a = heavy.legs["leg_a"].summary();
        assert_eq!(h_a.spike_prob_pct, 15.0);
        assert_eq!(h_a.spike_rtt_ms, 530);
        assert_eq!(h_a.reorder_pct, 4.0);
        assert!((h_a.loss_pct - 1.5).abs() < 1e-6);
    }
}
