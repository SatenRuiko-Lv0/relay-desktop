use std::time::Duration;

use rand::Rng;

/// Configuration for bounded exponential backoff with jitter on transient disconnect.
#[derive(Debug, Clone)]
pub struct ReconnectConfig {
    pub enabled: bool,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub multiplier: f64,
    pub jitter_ratio: f64,
    pub max_attempts: Option<u32>,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            initial_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(5),
            multiplier: 2.0,
            jitter_ratio: 0.2,
            max_attempts: None,
        }
    }
}

/// Stateful exponential backoff calculator.
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    cfg: ReconnectConfig,
    attempt: u32,
    current_base: Duration,
}

impl ReconnectBackoff {
    pub fn new(cfg: ReconnectConfig) -> Self {
        let current_base = cfg.initial_delay;
        Self {
            cfg,
            attempt: 0,
            current_base,
        }
    }

    /// Returns the next backoff delay, or `None` if reconnect is disabled or `max_attempts` exceeded.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if !self.cfg.enabled {
            return None;
        }
        if let Some(max) = self.cfg.max_attempts {
            if self.attempt >= max {
                return None;
            }
        }
        self.attempt = self.attempt.saturating_add(1);

        let base_ms = self.current_base.as_secs_f64() * 1000.0;
        let ratio = self.cfg.jitter_ratio.clamp(0.0, 0.9);
        let factor = if ratio > 0.0 {
            rand::thread_rng().gen_range((1.0 - ratio)..=(1.0 + ratio))
        } else {
            1.0
        };
        let jittered_ms = (base_ms * factor).max(1.0).round() as u64;

        let next_ms = (base_ms * self.cfg.multiplier.max(1.0))
            .min(self.cfg.max_delay.as_secs_f64() * 1000.0);
        self.current_base = Duration::from_millis(next_ms.round() as u64);

        Some(Duration::from_millis(jittered_ms))
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.cfg.enabled = enabled;
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
        self.current_base = self.cfg.initial_delay;
    }
}
