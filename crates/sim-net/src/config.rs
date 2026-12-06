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
