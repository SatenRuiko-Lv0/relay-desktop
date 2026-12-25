use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use core_proto::Role;
use rand::Rng;

use crate::error::TransportError;
use crate::lan::LanTransport;
use crate::noise_tcp::NoiseTcpTransport;
use crate::noise_udp::NoiseUdpTransport;
use crate::quic::{DialedQuicControl, QuicTransport};
use crate::tcp_relay::RawTcpTransport;
use crate::traits::{
    Transport, TransportConnectConfig, TransportConnector, TransportMode,
    DEFAULT_ROUTE_CACHE_TTL_SECS,
};
use crate::wss::{DialedWssControl, WssTransport};

/// Cache key identifying a relay endpoint pair (`wss_url`, `quic_addr`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteCacheKey {
    pub wss_url: String,
    pub quic_addr: Option<String>,
}

impl RouteCacheKey {
    pub fn from_config(config: &TransportConnectConfig) -> Self {
        Self {
            wss_url: config.endpoint.wss_url.clone(),
            quic_addr: config.endpoint.quic_addr.clone(),
        }
    }
}

/// Default TTL (seconds) for cached `TcpRelay -> WSS` fallback decisions (`60s`),
/// kept strictly separate from `Auto` mode's `prefer_wss_until` QUIC cache.
pub const DEFAULT_TCP_FALLBACK_CACHE_TTL_SECS: u64 = 60;
const MAX_ROUTE_CACHE_ENTRIES: usize = 128;

#[derive(Debug, Clone)]
struct CachedRoute {
    prefer_wss_until: Option<Instant>,
    prefer_wss_for_tcp_until: Option<Instant>,
    prefer_noise_udp_until: Option<Instant>,
    raw_tcp_fallback_reason: Option<String>,
    last_updated: Instant,
}

impl CachedRoute {
    fn new(now: Instant) -> Self {
        Self {
            prefer_wss_until: None,
            prefer_wss_for_tcp_until: None,
            prefer_noise_udp_until: None,
            raw_tcp_fallback_reason: None,
            last_updated: now,
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        self.prefer_wss_until.is_none_or(|exp| now >= exp)
            && self.prefer_wss_for_tcp_until.is_none_or(|exp| now >= exp)
            && self.prefer_noise_udp_until.is_none_or(|exp| now >= exp)
    }
}

fn evict_route_cache_if_full(
    map: &mut HashMap<RouteCacheKey, CachedRoute>,
    key: &RouteCacheKey,
    now: Instant,
) {
    if map.len() >= MAX_ROUTE_CACHE_ENTRIES && !map.contains_key(key) {
        map.retain(|_, v| !v.is_expired(now));
        if map.len() >= MAX_ROUTE_CACHE_ENTRIES {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.last_updated)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
    }
}

/// Thread-safe network route cache remembering:
/// - UDP-blocked endpoints (`prefer_wss_until`, 10-minute default TTL) for `TransportMode::Auto`
/// - `RPT1` Raw-TCP fallback endpoints (`prefer_wss_for_tcp_until`, 60-second TTL) for `TransportMode::TcpRelay`
///
/// The two entries are strictly isolated so a transient `TcpRelay` fallback NEVER poisons `Auto` mode's QUIC path.
#[derive(Debug)]
pub struct NetworkRouteCache {
    ttl: Duration,
    tcp_fallback_ttl: Duration,
    entries: Mutex<HashMap<RouteCacheKey, CachedRoute>>,
}

impl Default for NetworkRouteCache {
    fn default() -> Self {
        Self::new(Duration::from_secs(DEFAULT_ROUTE_CACHE_TTL_SECS))
    }
}

impl NetworkRouteCache {
    /// Creates a `NetworkRouteCache` with an explicit QUIC-skip TTL (canonical default is `600s` = 10 min)
    /// and a 60-second `TcpRelay -> WSS` fallback TTL.
    pub fn new(ttl: Duration) -> Self {
        Self::with_ttls(ttl, Duration::from_secs(DEFAULT_TCP_FALLBACK_CACHE_TTL_SECS))
    }

    /// Creates a `NetworkRouteCache` with explicit QUIC-skip and `TcpRelay`-fallback TTLs.
    pub fn with_ttls(ttl: Duration, tcp_fallback_ttl: Duration) -> Self {
        Self {
            ttl,
            tcp_fallback_ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Records that QUIC failed/blocked for `key`, preferring WSS in `Auto` mode for `ttl` from `now`.
    pub fn record_quic_blocked(&self, key: &RouteCacheKey, now: Instant) {
        let expires_at = now + self.ttl;
        let mut guard = self.entries.lock().unwrap();
        evict_route_cache_if_full(&mut guard, key, now);
        let entry = guard
            .entry(key.clone())
            .or_insert_with(|| CachedRoute::new(now));
        entry.prefer_wss_until = Some(expires_at);
        entry.last_updated = now;
    }

    /// Clears any cached `PreferWss` entry for `key` after a healthy QUIC connect.
    pub fn record_quic_ok(&self, key: &RouteCacheKey) {
        let mut guard = self.entries.lock().unwrap();
        if let Some(entry) = guard.get_mut(key) {
            entry.prefer_wss_until = None;
            if entry.prefer_wss_for_tcp_until.is_none()
                && entry.prefer_noise_udp_until.is_none()
            {
                guard.remove(key);
            }
        }
    }

    /// Returns `true` iff `key` has an unexpired `PreferWss` entry for `Auto` mode at `now`.
    pub fn should_skip_quic(&self, key: &RouteCacheKey, now: Instant) -> bool {
        let mut guard = self.entries.lock().unwrap();
        match guard.get_mut(key) {
            Some(entry) => match entry.prefer_wss_until {
                Some(exp) if now < exp => true,
                Some(_) => {
                    entry.prefer_wss_until = None;
                    if entry.prefer_wss_for_tcp_until.is_none()
                        && entry.prefer_noise_udp_until.is_none()
                    {
                        guard.remove(key);
                    }
                    false
                }
                None => false,
            },
            None => false,
        }
    }

    /// Records that `RawTcpTransport` (`RPT1`) fell back to WSS for `key`, caching `prefer_wss_for_tcp_until`
    /// for `tcp_fallback_ttl` (60s default) without touching `Auto` mode's `prefer_wss_until`.
    pub fn record_raw_tcp_fallback(&self, key: &RouteCacheKey, reason: &str, now: Instant) {
        let expires_at = now + self.tcp_fallback_ttl;
        let mut guard = self.entries.lock().unwrap();
        evict_route_cache_if_full(&mut guard, key, now);
        let entry = guard
            .entry(key.clone())
            .or_insert_with(|| CachedRoute::new(now));
        entry.prefer_wss_for_tcp_until = Some(expires_at);
        entry.raw_tcp_fallback_reason = Some(reason.to_owned());
        entry.last_updated = now;
    }

    /// Clears any cached `TcpRelay -> WSS` fallback entry for `key` after a healthy `RPT1` connect.
    pub fn record_raw_tcp_ok(&self, key: &RouteCacheKey) {
        let mut guard = self.entries.lock().unwrap();
        if let Some(entry) = guard.get_mut(key) {
            entry.prefer_wss_for_tcp_until = None;
            entry.raw_tcp_fallback_reason = None;
            if entry.prefer_wss_until.is_none() && entry.prefer_noise_udp_until.is_none() {
                guard.remove(key);
            }
        }
    }

    /// Returns `true` iff `key` has an unexpired `prefer_wss_for_tcp_until` entry at `now`.
    pub fn should_skip_raw_tcp(&self, key: &RouteCacheKey, now: Instant) -> bool {
        let mut guard = self.entries.lock().unwrap();
        match guard.get_mut(key) {
            Some(entry) => match entry.prefer_wss_for_tcp_until {
                Some(exp) if now < exp => true,
                Some(_) => {
                    entry.prefer_wss_for_tcp_until = None;
                    entry.raw_tcp_fallback_reason = None;
                    if entry.prefer_wss_until.is_none()
                        && entry.prefer_noise_udp_until.is_none()
                    {
                        guard.remove(key);
                    }
                    false
                }
                None => false,
            },
            None => false,
        }
    }

    /// Records that zero-cert `NoiseTcpTransport` (`9444/tcp`) fell back to `NoiseUdpTransport`
    /// for `tcp_fallback_ttl` (60s default) so legacy UDP-only servers are not stalled per retry.
    pub fn record_noise_tcp_fallback(&self, key: &RouteCacheKey, now: Instant) {
        let expires_at = now + self.tcp_fallback_ttl;
        let mut guard = self.entries.lock().unwrap();
        evict_route_cache_if_full(&mut guard, key, now);
        let entry = guard
            .entry(key.clone())
            .or_insert_with(|| CachedRoute::new(now));
        entry.prefer_noise_udp_until = Some(expires_at);
        entry.last_updated = now;
    }

    /// Clears any cached `NoiseTcp -> NoiseUdp` fallback entry after a healthy `NoiseTcp` connect.
    pub fn record_noise_tcp_ok(&self, key: &RouteCacheKey) {
        let mut guard = self.entries.lock().unwrap();
        if let Some(entry) = guard.get_mut(key) {
            entry.prefer_noise_udp_until = None;
            if entry.prefer_wss_until.is_none() && entry.prefer_wss_for_tcp_until.is_none() {
                guard.remove(key);
            }
        }
    }

    /// Returns `true` iff `key` has an unexpired `prefer_noise_udp_until` entry at `now`.
    pub fn should_skip_noise_tcp(&self, key: &RouteCacheKey, now: Instant) -> bool {
        let mut guard = self.entries.lock().unwrap();
        match guard.get_mut(key) {
            Some(entry) => match entry.prefer_noise_udp_until {
                Some(exp) if now < exp => true,
                Some(_) => {
                    entry.prefer_noise_udp_until = None;
                    if entry.prefer_wss_until.is_none() && entry.prefer_wss_for_tcp_until.is_none()
                    {
                        guard.remove(key);
                    }
                    false
                }
                None => false,
            },
            None => false,
        }
    }

    /// Returns the surfaced `raw_tcp_fallback_reason` for `key`, if any.
    pub fn last_raw_tcp_fallback_reason(&self, key: &RouteCacheKey) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .get(key)
            .and_then(|e| e.raw_tcp_fallback_reason.clone())
    }

    /// Returns the number of cached route entries.
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// Returns `true` if no route decisions are cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clears all cached entries.
    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

fn classify_raw_tcp_fallback_reason(err: &TransportError) -> String {
    match err {
        TransportError::Timeout { stage, timeout_ms } => {
            format!("timeout:{stage}({timeout_ms}ms)")
        }
        TransportError::Closed => "closed_by_peer_or_legacy_relay".to_string(),
        TransportError::Proto(pe) => format!("protocol_mismatch:{pe}"),
        TransportError::Io(ioe) => format!("io_error:{:?}:{ioe}", ioe.kind()),
        other => format!("connect_error:{other}"),
    }
}

fn wrap_lan<T: Transport + 'static>(inner: T, cfg: &TransportConnectConfig) -> Box<dyn Transport> {
    Box::new(LanTransport::from_connect_config(Arc::new(inner), cfg))
}

/// Automatic transport selector implementing:
/// - `TransportMode::ForceWss`: `0ms` UDP skip -> `WssTransport`.
/// - `TransportMode::ForceQuic`: `QuicTransport` only (no WSS fallback).
/// - `TransportMode::Auto`: hedged Happy-Eyeballs QUIC -> WSS fallback abandoning QUIC in `<= 500ms`
///   on UDP-blackholed networks, letting in-flight WSS finish up to `wss_connect_timeout_ms`,
///   recording `PreferWss` in the 10-minute [`NetworkRouteCache`], and wrapping with [`LanTransport`].
pub struct AutoTransport;

impl AutoTransport {
    /// Connects `Channel::Control` according to `config.mode` and `cache`.
    pub async fn connect(
        config: TransportConnectConfig,
        cache: &NetworkRouteCache,
    ) -> Result<Box<dyn Transport>, TransportError> {
        let key = RouteCacheKey::from_config(&config);
        if config.endpoint.is_noise_udp() {
            let lan_cfg = config.clone();
            if config.mode == TransportMode::NoiseUdp {
                let noise = NoiseUdpTransport::connect_control(config).await?;
                return Ok(wrap_lan(noise, &lan_cfg));
            }
            if !cache.should_skip_noise_tcp(&key, Instant::now()) {
                let tcp_cfg = config.clone();
                match NoiseTcpTransport::connect_control_with_timeout(
                    tcp_cfg,
                    Duration::from_millis(3000),
                )
                .await
                {
                    Ok(tcp) => {
                        cache.record_noise_tcp_ok(&key);
                        return Ok(wrap_lan(tcp, &lan_cfg));
                    }
                    Err(e @ TransportError::RelayAuthRejected { .. })
                    | Err(e @ TransportError::InsecureNonLocalRejected(_)) => return Err(e),
                    Err(tcp_err) => {
                        tracing::warn!(
                            error = %tcp_err,
                            "NoiseTcpTransport unavailable on port; falling back to NoiseUdpTransport"
                        );
                        let noise = NoiseUdpTransport::connect_control(config).await?;
                        cache.record_noise_tcp_fallback(&key, Instant::now());
                        return Ok(wrap_lan(noise, &lan_cfg));
                    }
                }
            }
            let noise = NoiseUdpTransport::connect_control(config).await?;
            return Ok(wrap_lan(noise, &lan_cfg));
        }
        if config.mode == TransportMode::NoiseUdp {
            let lan_cfg = config.clone();
            let noise = NoiseUdpTransport::connect_control(config).await?;
            return Ok(wrap_lan(noise, &lan_cfg));
        }
        match config.mode {
            TransportMode::NoiseUdp => unreachable!(),
            TransportMode::ForceWss => {
                let lan_cfg = config.clone();
                let wss = WssTransport::connect_control(config).await?;
                Ok(wrap_lan(wss, &lan_cfg))
            }
            TransportMode::ForceQuic => {
                if config.endpoint.quic_addr.is_none() {
                    return Err(TransportError::InvalidConfig(
                        "ForceQuic requires endpoint.quic_addr".into(),
                    ));
                }
                let lan_cfg = config.clone();
                let quic = QuicTransport::connect_control(config).await?;
                Ok(wrap_lan(quic, &lan_cfg))
            }
            TransportMode::TcpRelay => {
                let lan_cfg = config.clone();
                let now = Instant::now();
                if cache.should_skip_raw_tcp(&key, now) {
                    let raw_tcp_fallback_reason = cache
                        .last_raw_tcp_fallback_reason(&key)
                        .unwrap_or_else(|| "cached_60s_wss_fallback".to_string());
                    tracing::warn!(
                        raw_tcp_fallback_reason = %raw_tcp_fallback_reason,
                        wss_url = %key.wss_url,
                        "RawTcpTransport (RPT1) skipped via 60s TcpRelay fallback cache; dialing WSS"
                    );
                    let wss = WssTransport::connect_control(config).await?;
                    return Ok(wrap_lan(wss, &lan_cfg));
                }
                let raw_cfg = config.clone();
                match RawTcpTransport::connect_control(raw_cfg).await {
                    Ok(raw) => {
                        cache.record_raw_tcp_ok(&key);
                        Ok(wrap_lan(raw, &lan_cfg))
                    }
                    Err(e @ TransportError::RelayAuthRejected { .. })
                    | Err(e @ TransportError::InsecureNonLocalRejected(_)) => Err(e),
                    Err(raw_err) => {
                        let raw_tcp_fallback_reason = classify_raw_tcp_fallback_reason(&raw_err);
                        tracing::warn!(
                            raw_tcp_fallback_reason = %raw_tcp_fallback_reason,
                            error = %raw_err,
                            wss_url = %key.wss_url,
                            "RawTcpTransport (RPT1) unavailable on relay endpoint; attempting WSS fallback"
                        );
                        let wss = WssTransport::connect_control(config).await?;
                        // Record the 60s Raw TCP -> WSS fallback cache ONLY AFTER WSS succeeds so
                        // dual-failure outages (offline, DNS blip, relay restart) never poison the cache.
                        cache.record_raw_tcp_fallback(
                            &key,
                            &raw_tcp_fallback_reason,
                            Instant::now(),
                        );
                        Ok(wrap_lan(wss, &lan_cfg))
                    }
                }
            }
            TransportMode::Auto => {
                let now = Instant::now();
                if config.endpoint.quic_addr.is_none() || cache.should_skip_quic(&key, now) {
                    let lan_cfg = config.clone();
                    let wss = WssTransport::connect_control(config).await?;
                    return Ok(wrap_lan(wss, &lan_cfg));
                }

                if config.role == Role::Host {
                    return Self::connect_host_auto(config, cache, key).await;
                }

                let lan_cfg = config.clone();
                let mut wss_config = config.clone();
                {
                    let orig_conn_id = wss_config.conn_id;
                    let mut rng = rand::thread_rng();
                    let mut fresh = rng.gen_range(1..=u64::MAX);
                    while fresh == orig_conn_id {
                        fresh = rng.gen_range(1..=u64::MAX);
                    }
                    wss_config.conn_id = fresh;
                }
                let budget_ms = config.quic_fallback_budget_ms.max(50);
                let budget = Duration::from_millis(budget_ms);
                let hedge_delay = Duration::from_millis(
                    config
                        .quic_hedge_delay_ms
                        .min(budget_ms.saturating_sub(20)),
                );
                let hard_cutoff = Duration::from_millis(
                    config
                        .quic_hard_cutoff_ms
                        .max(hedge_delay.as_millis() as u64)
                        .min(budget_ms.saturating_sub(10)),
                );
                let wss_timeout = Duration::from_millis(config.wss_connect_timeout_ms.max(100));

                let started = tokio::time::Instant::now();
                let hedge_at = started + hedge_delay;
                let hard_cutoff_at = started + hard_cutoff;
                let quic_budget_at = started + budget;

                let mut quic_fut = Some(Box::pin(QuicTransport::connect_control(config)));

                // Phase 1 (0 .. hedge_delay): Give QUIC a head start.
                let hedge_sleep = tokio::time::sleep_until(hedge_at);
                tokio::pin!(hedge_sleep);

                let mut quic_err: Option<TransportError> = None;
                tokio::select! {
                    biased;
                    res = quic_fut.as_mut().unwrap() => {
                        match res {
                            Ok(q) => {
                                cache.record_quic_ok(&key);
                                return Ok(wrap_lan(q, &lan_cfg));
                            }
                            Err(e @ TransportError::RelayAuthRejected { .. })
                            | Err(e @ TransportError::InsecureNonLocalRejected(_)) => {
                                return Err(e);
                            }
                            Err(e) => {
                                quic_err = Some(e);
                                quic_fut = None;
                            }
                        }
                    }
                    _ = &mut hedge_sleep => {}
                }

                // Start WSS immediately if QUIC failed early, or at `hedge_delay` in parallel.
                // WSS always gets up to `wss_timeout` (not aborted at the 500ms QUIC cutoff).
                let wss_deadline = tokio::time::Instant::now() + wss_timeout;
                let mut wss_fut = Box::pin(WssTransport::connect_control(wss_config));

                if let Some(qerr) = quic_err {
                    return match tokio::time::timeout_at(wss_deadline, wss_fut).await {
                        Ok(Ok(wss)) => {
                            cache.record_quic_blocked(&key, Instant::now());
                            Ok(wrap_lan(wss, &lan_cfg))
                        }
                        Ok(Err(e @ TransportError::RelayAuthRejected { .. }))
                        | Ok(Err(e @ TransportError::InsecureNonLocalRejected(_))) => Err(e),
                        Ok(Err(wss_err)) => Err(TransportError::AllFailed(vec![
                            format!("quic: {qerr}"),
                            format!("wss: {wss_err}"),
                        ])),
                        Err(_) => Err(TransportError::Timeout {
                            stage: "auto_wss_fallback",
                            timeout_ms: wss_timeout.as_millis() as u64,
                        }),
                    };
                }

                // Phase 2 (hedge_delay .. quic_budget): Race QUIC vs hedged WSS.
                // - Low-RTT UDP blackhole: WSS finishes early, held until `hard_cutoff` (<= 500ms), then returned.
                // - High-RTT UDP blackhole: at `quic_budget` (500ms), ONLY QUIC is abandoned & `PreferWss` cached;
                //   already-started `wss_fut` continues into Phase 3 up to `wss_deadline`.
                let cutoff_sleep = tokio::time::sleep_until(hard_cutoff_at);
                let budget_sleep = tokio::time::sleep_until(quic_budget_at);
                tokio::pin!(cutoff_sleep);
                tokio::pin!(budget_sleep);

                let mut past_hard_cutoff = false;
                let mut ready_wss: Option<WssTransport> = None;
                let mut wss_err: Option<TransportError> = None;

                while let Some(q_fut) = quic_fut.as_mut() {
                    tokio::select! {
                        biased;
                        res = q_fut => {
                            quic_fut = None;
                            match res {
                                Ok(q) => {
                                    if let Some(wss) = ready_wss.take() {
                                        tokio::spawn(async move { let _ = wss.close().await; });
                                    }
                                    cache.record_quic_ok(&key);
                                    return Ok(wrap_lan(q, &lan_cfg));
                                }
                                Err(e @ TransportError::RelayAuthRejected { .. })
                                | Err(e @ TransportError::InsecureNonLocalRejected(_)) => {
                                    if let Some(wss) = ready_wss.take() {
                                        tokio::spawn(async move { let _ = wss.close().await; });
                                    }
                                    return Err(e);
                                }
                                Err(e) => {
                                    quic_err = Some(e);
                                    if let Some(wss) = ready_wss.take() {
                                        cache.record_quic_blocked(&key, Instant::now());
                                        return Ok(wrap_lan(wss, &lan_cfg));
                                    }
                                    if let Some(werr) = wss_err.take() {
                                        return Err(TransportError::AllFailed(vec![
                                            format!("quic: {}", quic_err.unwrap()),
                                            format!("wss: {werr}"),
                                        ]));
                                    }
                                }
                            }
                        }
                        res = &mut wss_fut, if ready_wss.is_none() && wss_err.is_none() => {
                            match res {
                                Ok(wss) => {
                                    if past_hard_cutoff || tokio::time::Instant::now() >= hard_cutoff_at {
                                        drop(quic_fut.take());
                                        cache.record_quic_blocked(&key, Instant::now());
                                        return Ok(wrap_lan(wss, &lan_cfg));
                                    }
                                    ready_wss = Some(wss);
                                }
                                Err(e @ TransportError::RelayAuthRejected { .. })
                                | Err(e @ TransportError::InsecureNonLocalRejected(_)) => {
                                    drop(quic_fut.take());
                                    return Err(e);
                                }
                                Err(e) => {
                                    wss_err = Some(e);
                                }
                            }
                        }
                        _ = &mut cutoff_sleep, if !past_hard_cutoff => {
                            past_hard_cutoff = true;
                            if let Some(wss) = ready_wss.take() {
                                drop(quic_fut.take());
                                cache.record_quic_blocked(&key, Instant::now());
                                return Ok(wrap_lan(wss, &lan_cfg));
                            }
                        }
                        _ = &mut budget_sleep => {
                            drop(quic_fut.take());
                            if let Some(wss) = ready_wss.take() {
                                cache.record_quic_blocked(&key, Instant::now());
                                return Ok(wrap_lan(wss, &lan_cfg));
                            }
                            if let Some(werr) = wss_err.take() {
                                return Err(TransportError::AllFailed(vec![
                                    format!("quic: timeout after {}ms", budget.as_millis()),
                                    format!("wss: {werr}"),
                                ]));
                            }
                            cache.record_quic_blocked(&key, Instant::now());
                            break;
                        }
                    }
                }

                // Phase 3: QUIC failed or was abandoned at `quic_budget`; allow in-flight `wss_fut`
                // to finish up to `wss_deadline` without aborting it at 500ms.
                match tokio::time::timeout_at(wss_deadline, wss_fut).await {
                    Ok(Ok(wss)) => {
                        cache.record_quic_blocked(&key, Instant::now());
                        Ok(wrap_lan(wss, &lan_cfg))
                    }
                    Ok(Err(e @ TransportError::RelayAuthRejected { .. }))
                    | Ok(Err(e @ TransportError::InsecureNonLocalRejected(_))) => {
                        cache.record_quic_ok(&key);
                        Err(e)
                    }
                    Ok(Err(werr)) => {
                        cache.record_quic_ok(&key);
                        let qmsg = quic_err
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| format!("timeout after {}ms", budget.as_millis()));
                        Err(TransportError::AllFailed(vec![
                            format!("quic: {qmsg}"),
                            format!("wss: {werr}"),
                        ]))
                    }
                    Err(_) => {
                        cache.record_quic_ok(&key);
                        Err(TransportError::Timeout {
                            stage: "auto_wss_fallback",
                            timeout_ms: wss_timeout.as_millis() as u64,
                        })
                    }
                }
            }
        }
    }

    /// Two-phase `Role::Host` Auto hedging:
    /// Races QUIC handshake + `open_bi` against WSS TCP/TLS/WS upgrade WITHOUT sending `"RP"`,
    /// then sends `"RP"` ONLY on the single chosen winner. This prevents two simultaneous
    /// `conn_id = 0` Host standbys from prematurely pairing-and-kicking a waiting `pending_client`
    /// or overwriting the winning `host_standby` after `hard_cutoff`.
    async fn connect_host_auto(
        config: TransportConnectConfig,
        cache: &NetworkRouteCache,
        key: RouteCacheKey,
    ) -> Result<Box<dyn Transport>, TransportError> {
        type DialFut =
            Pin<Box<dyn Future<Output = Result<DialedQuicControl, TransportError>> + Send>>;
        type RegFut = Pin<Box<dyn Future<Output = Result<QuicTransport, TransportError>> + Send>>;
        enum HostQuicInner {
            Dialing(DialFut),
            Registering {
                fut: RegFut,
                conn: quinn::Connection,
            },
            Done,
        }
        struct HostQuicState(HostQuicInner);
        impl HostQuicState {
            fn dialing(fut: DialFut) -> Self {
                Self(HostQuicInner::Dialing(fut))
            }
            fn set_registering(&mut self, fut: RegFut, conn: quinn::Connection) {
                self.0 = HostQuicInner::Registering { fut, conn };
            }
            fn is_dialing(&self) -> bool {
                matches!(self.0, HostQuicInner::Dialing(_))
            }
            fn is_done(&self) -> bool {
                matches!(self.0, HostQuicInner::Done)
            }
            fn abort(&mut self) {
                let prev = std::mem::replace(&mut self.0, HostQuicInner::Done);
                if let HostQuicInner::Registering { fut, conn } = prev {
                    drop(fut);
                    conn.close(0u32.into(), b"auto_quic_aborted");
                }
            }
            async fn poll_next(
                &mut self,
            ) -> Result<EitherHostQuic, TransportError> {
                match &mut self.0 {
                    HostQuicInner::Dialing(fut) => {
                        let res = fut.await.map(|d| EitherHostQuic::Dialed(Box::new(d)));
                        self.0 = HostQuicInner::Done;
                        res
                    }
                    HostQuicInner::Registering { fut, .. } => {
                        let res = fut.await.map(|q| EitherHostQuic::Registered(Box::new(q)));
                        self.0 = HostQuicInner::Done;
                        res
                    }
                    HostQuicInner::Done => std::future::pending().await,
                }
            }
        }
        impl Drop for HostQuicState {
            fn drop(&mut self) {
                self.abort();
            }
        }
        enum EitherHostQuic {
            Dialed(Box<DialedQuicControl>),
            Registered(Box<QuicTransport>),
        }

        let lan_cfg = config.clone();
        let wss_config = config.clone();
        let budget_ms = config.quic_fallback_budget_ms.max(50);
        let budget = Duration::from_millis(budget_ms);
        let hedge_delay = Duration::from_millis(
            config
                .quic_hedge_delay_ms
                .min(budget_ms.saturating_sub(20)),
        );
        let hard_cutoff = Duration::from_millis(
            config
                .quic_hard_cutoff_ms
                .max(hedge_delay.as_millis() as u64)
                .min(budget_ms.saturating_sub(10)),
        );
        let wss_timeout = Duration::from_millis(config.wss_connect_timeout_ms.max(100));

        let started = tokio::time::Instant::now();
        let hedge_at = started + hedge_delay;
        let hard_cutoff_at = started + hard_cutoff;
        let quic_budget_at = started + budget;

        let mut quic_state =
            HostQuicState::dialing(Box::pin(QuicTransport::dial_control_no_0rtt(config)));
        let hedge_sleep = tokio::time::sleep_until(hedge_at);
        tokio::pin!(hedge_sleep);

        let mut quic_err: Option<TransportError> = None;
        while !quic_state.is_done() {
            tokio::select! {
                biased;
                res = quic_state.poll_next() => {
                    match res {
                        Ok(EitherHostQuic::Dialed(dialed_q)) => {
                            let conn = dialed_q.connection.clone();
                            quic_state.set_registering(
                                Box::pin(QuicTransport::finish_control_registration(*dialed_q)),
                                conn,
                            );
                        }
                        Ok(EitherHostQuic::Registered(q)) => {
                            cache.record_quic_ok(&key);
                            return Ok(wrap_lan(*q, &lan_cfg));
                        }
                        Err(e @ TransportError::RelayAuthRejected { .. })
                        | Err(e @ TransportError::InsecureNonLocalRejected(_)) => {
                            quic_state.abort();
                            return Err(e);
                        }
                        Err(e) => {
                            quic_state.abort();
                            quic_err = Some(e);
                            break;
                        }
                    }
                }
                _ = &mut hedge_sleep => break,
            }
        }

        let wss_deadline = tokio::time::Instant::now() + wss_timeout;
        let mut wss_dial_fut = Box::pin(WssTransport::dial_control(wss_config));

        if let Some(qerr) = quic_err {
            return match tokio::time::timeout_at(wss_deadline, async {
                let dialed_w = wss_dial_fut.await?;
                WssTransport::finish_control_registration(dialed_w).await
            })
            .await
            {
                Ok(Ok(wss)) => {
                    cache.record_quic_blocked(&key, Instant::now());
                    Ok(wrap_lan(wss, &lan_cfg))
                }
                Ok(Err(e @ TransportError::RelayAuthRejected { .. }))
                | Ok(Err(e @ TransportError::InsecureNonLocalRejected(_))) => Err(e),
                Ok(Err(wss_err)) => Err(TransportError::AllFailed(vec![
                    format!("quic: {qerr}"),
                    format!("wss: {wss_err}"),
                ])),
                Err(_) => Err(TransportError::Timeout {
                    stage: "auto_wss_fallback",
                    timeout_ms: wss_timeout.as_millis() as u64,
                }),
            };
        }

        let cutoff_sleep = tokio::time::sleep_until(hard_cutoff_at);
        let budget_sleep = tokio::time::sleep_until(quic_budget_at);
        tokio::pin!(cutoff_sleep);
        tokio::pin!(budget_sleep);

        let mut past_hard_cutoff = false;
        let mut ready_wss: Option<DialedWssControl> = None;
        let mut wss_err: Option<TransportError> = None;

        while !quic_state.is_done() {
            tokio::select! {
                biased;
                res = quic_state.poll_next() => {
                    match res {
                        Ok(EitherHostQuic::Dialed(dialed_q)) => {
                            let conn = dialed_q.connection.clone();
                            quic_state.set_registering(
                                Box::pin(QuicTransport::finish_control_registration(*dialed_q)),
                                conn,
                            );
                        }
                        Ok(EitherHostQuic::Registered(q)) => {
                            if let Some(w) = ready_wss.take() {
                                tokio::spawn(w.abort());
                            }
                            cache.record_quic_ok(&key);
                            return Ok(wrap_lan(*q, &lan_cfg));
                        }
                        Err(e @ TransportError::RelayAuthRejected { .. })
                        | Err(e @ TransportError::InsecureNonLocalRejected(_)) => {
                            quic_state.abort();
                            if let Some(w) = ready_wss.take() {
                                tokio::spawn(w.abort());
                            }
                            return Err(e);
                        }
                        Err(e) => {
                            quic_state.abort();
                            quic_err = Some(e);
                            if let Some(dialed_w) = ready_wss.take() {
                                return Self::commit_host_wss(
                                    dialed_w,
                                    &lan_cfg,
                                    cache,
                                    &key,
                                    quic_err.as_ref(),
                                )
                                .await;
                            }
                            if let Some(werr) = wss_err.take() {
                                return Err(TransportError::AllFailed(vec![
                                    format!("quic: {}", quic_err.unwrap()),
                                    format!("wss: {werr}"),
                                ]));
                            }
                        }
                    }
                }
                res = &mut wss_dial_fut, if ready_wss.is_none() && wss_err.is_none() => {
                    match res {
                        Ok(dialed_w) => {
                            if quic_state.is_dialing()
                                && (past_hard_cutoff || tokio::time::Instant::now() >= hard_cutoff_at)
                            {
                                quic_state.abort();
                                return Self::commit_host_wss(
                                    dialed_w,
                                    &lan_cfg,
                                    cache,
                                    &key,
                                    quic_err.as_ref(),
                                )
                                .await;
                            }
                            ready_wss = Some(dialed_w);
                        }
                        Err(e @ TransportError::RelayAuthRejected { .. })
                        | Err(e @ TransportError::InsecureNonLocalRejected(_)) => {
                            quic_state.abort();
                            return Err(e);
                        }
                        Err(e) => {
                            wss_err = Some(e);
                        }
                    }
                }
                _ = &mut cutoff_sleep, if !past_hard_cutoff => {
                    past_hard_cutoff = true;
                    if quic_state.is_dialing() {
                        if let Some(dialed_w) = ready_wss.take() {
                            quic_state.abort();
                            return Self::commit_host_wss(
                                dialed_w,
                                &lan_cfg,
                                cache,
                                &key,
                                quic_err.as_ref(),
                            )
                            .await;
                        }
                    }
                }
                _ = &mut budget_sleep => {
                    quic_state.abort();
                    if let Some(dialed_w) = ready_wss.take() {
                        return Self::commit_host_wss(
                            dialed_w,
                            &lan_cfg,
                            cache,
                            &key,
                            quic_err.as_ref(),
                        )
                        .await;
                    }
                    if let Some(werr) = wss_err.take() {
                        return Err(TransportError::AllFailed(vec![
                            format!("quic: timeout after {}ms", budget.as_millis()),
                            format!("wss: {werr}"),
                        ]));
                    }
                    cache.record_quic_blocked(&key, Instant::now());
                    break;
                }
            }
        }

        match tokio::time::timeout_at(wss_deadline, async {
            let dialed_w = wss_dial_fut.await?;
            WssTransport::finish_control_registration(dialed_w).await
        })
        .await
        {
            Ok(Ok(wss)) => {
                cache.record_quic_blocked(&key, Instant::now());
                Ok(wrap_lan(wss, &lan_cfg))
            }
            Ok(Err(e @ TransportError::RelayAuthRejected { .. }))
            | Ok(Err(e @ TransportError::InsecureNonLocalRejected(_))) => {
                cache.record_quic_ok(&key);
                Err(e)
            }
            Ok(Err(werr)) => {
                cache.record_quic_ok(&key);
                let qmsg = quic_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| format!("timeout after {}ms", budget.as_millis()));
                Err(TransportError::AllFailed(vec![
                    format!("quic: {qmsg}"),
                    format!("wss: {werr}"),
                ]))
            }
            Err(_) => {
                cache.record_quic_ok(&key);
                Err(TransportError::Timeout {
                    stage: "auto_wss_fallback",
                    timeout_ms: wss_timeout.as_millis() as u64,
                })
            }
        }
    }

    async fn commit_host_wss(
        dialed_w: DialedWssControl,
        lan_cfg: &TransportConnectConfig,
        cache: &NetworkRouteCache,
        key: &RouteCacheKey,
        quic_err: Option<&TransportError>,
    ) -> Result<Box<dyn Transport>, TransportError> {
        match WssTransport::finish_control_registration(dialed_w).await {
            Ok(wss) => {
                cache.record_quic_blocked(key, Instant::now());
                Ok(wrap_lan(wss, lan_cfg))
            }
            Err(e @ TransportError::RelayAuthRejected { .. })
            | Err(e @ TransportError::InsecureNonLocalRejected(_)) => Err(e),
            Err(werr) => {
                let qmsg = quic_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "quic abandoned/slower than WSS hard_cutoff".to_string());
                Err(TransportError::AllFailed(vec![
                    format!("quic: {qmsg}"),
                    format!("wss: {werr}"),
                ]))
            }
        }
    }
}

/// Default [`TransportConnector`] backed by [`AutoTransport`] and a shared [`NetworkRouteCache`].
#[derive(Debug, Default)]
pub struct DefaultTransportConnector {
    cache: Arc<NetworkRouteCache>,
}

impl DefaultTransportConnector {
    pub fn new(cache: Arc<NetworkRouteCache>) -> Self {
        Self { cache }
    }

    pub fn cache(&self) -> &Arc<NetworkRouteCache> {
        &self.cache
    }
}

#[async_trait]
impl TransportConnector for DefaultTransportConnector {
    async fn connect_control(
        &self,
        config: TransportConnectConfig,
    ) -> Result<Box<dyn Transport>, TransportError> {
        AutoTransport::connect(config, &self.cache).await
    }

    fn clear_route_cache(&self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_route_cache_caps_entries_at_128_and_evicts_oldest() {
        let cache = NetworkRouteCache::new(Duration::from_secs(600));
        let t0 = Instant::now();
        for i in 0..(MAX_ROUTE_CACHE_ENTRIES + 10) {
            let key = RouteCacheKey {
                wss_url: format!("wss://relay-{i}.example.com:8443/v1/connect"),
                quic_addr: Some(format!("relay-{i}.example.com:8444")),
            };
            cache.record_quic_blocked(&key, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(cache.len(), MAX_ROUTE_CACHE_ENTRIES);

        let oldest = RouteCacheKey {
            wss_url: "wss://relay-0.example.com:8443/v1/connect".into(),
            quic_addr: Some("relay-0.example.com:8444".into()),
        };
        let newest = RouteCacheKey {
            wss_url: format!(
                "wss://relay-{}.example.com:8443/v1/connect",
                MAX_ROUTE_CACHE_ENTRIES + 9
            ),
            quic_addr: Some(format!(
                "relay-{}.example.com:8444",
                MAX_ROUTE_CACHE_ENTRIES + 9
            )),
        };
        assert!(!cache.should_skip_quic(&oldest, t0 + Duration::from_secs(1)));
        assert!(cache.should_skip_quic(&newest, t0 + Duration::from_secs(1)));
    }
}
