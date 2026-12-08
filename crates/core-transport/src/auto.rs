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

#[derive(Debug, Clone, Copy)]
struct CachedRoute {
    prefer_wss_until: Instant,
}

/// Thread-safe 10-minute network route cache remembering UDP-blocked endpoints so
/// subsequent connections skip QUIC probing in `0ms` until TTL expiry.
#[derive(Debug)]
pub struct NetworkRouteCache {
    ttl: Duration,
    entries: Mutex<HashMap<RouteCacheKey, CachedRoute>>,
}

impl Default for NetworkRouteCache {
    fn default() -> Self {
        Self::new(Duration::from_secs(DEFAULT_ROUTE_CACHE_TTL_SECS))
    }
}

impl NetworkRouteCache {
    /// Creates a `NetworkRouteCache` with an explicit TTL (canonical default is `600s` = 10 min).
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Records that QUIC failed/blocked for `key`, preferring WSS for `ttl` from `now`.
    pub fn record_quic_blocked(&self, key: &RouteCacheKey, now: Instant) {
        let expires_at = now + self.ttl;
        self.entries.lock().unwrap().insert(
            key.clone(),
            CachedRoute {
                prefer_wss_until: expires_at,
            },
        );
    }

    /// Clears any cached `PreferWss` entry for `key` after a healthy QUIC connect.
    pub fn record_quic_ok(&self, key: &RouteCacheKey) {
        self.entries.lock().unwrap().remove(key);
    }

    /// Returns `true` iff `key` has an unexpired `PreferWss` entry at `now`.
    pub fn should_skip_quic(&self, key: &RouteCacheKey, now: Instant) -> bool {
        let mut guard = self.entries.lock().unwrap();
        match guard.get(key) {
            Some(entry) if now < entry.prefer_wss_until => true,
            Some(_) => {
                guard.remove(key);
                false
            }
            None => false,
        }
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
        match config.mode {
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
                let raw_cfg = config.clone();
                match RawTcpTransport::connect_control(raw_cfg).await {
                    Ok(raw) => Ok(wrap_lan(raw, &lan_cfg)),
                    Err(e @ TransportError::RelayAuthRejected { .. })
                    | Err(e @ TransportError::InsecureNonLocalRejected(_)) => Err(e),
                    Err(raw_err) => {
                        tracing::info!(
                            error = %raw_err,
                            "RawTcpTransport (RPT1) unavailable on relay endpoint; transparently falling back to WSS"
                        );
                        let wss = WssTransport::connect_control(config).await?;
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
        enum HostQuicState {
            Dialing(DialFut),
            Registering {
                fut: RegFut,
                conn: quinn::Connection,
            },
            Done,
        }
        impl HostQuicState {
            fn is_dialing(&self) -> bool {
                matches!(self, Self::Dialing(_))
            }
            fn is_done(&self) -> bool {
                matches!(self, Self::Done)
            }
            fn abort(&mut self) {
                let prev = std::mem::replace(self, Self::Done);
                if let Self::Registering { fut, conn } = prev {
                    drop(fut);
                    conn.close(0u32.into(), b"auto_quic_aborted");
                }
            }
            async fn poll_next(
                &mut self,
            ) -> Result<EitherHostQuic, TransportError> {
                match self {
                    Self::Dialing(fut) => fut.await.map(|d| EitherHostQuic::Dialed(Box::new(d))),
                    Self::Registering { fut, .. } => {
                        fut.await.map(|q| EitherHostQuic::Registered(Box::new(q)))
                    }
                    Self::Done => std::future::pending().await,
                }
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
            HostQuicState::Dialing(Box::pin(QuicTransport::dial_control(config)));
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
                            quic_state = HostQuicState::Registering {
                                fut: Box::pin(QuicTransport::finish_control_registration(*dialed_q)),
                                conn,
                            };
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
                            quic_state = HostQuicState::Registering {
                                fut: Box::pin(QuicTransport::finish_control_registration(*dialed_q)),
                                conn,
                            };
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
