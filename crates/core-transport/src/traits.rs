use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use core_proto::{Channel, FecMode, LanCandidates, RelayEndpointConfig, RelayReply, RelayStatus, Role};

use tokio::sync::{watch, MutexGuard};

use crate::error::TransportError;

pub(crate) async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) async fn wait_epoch_changed(rx: &mut watch::Receiver<u64>, start_epoch: u64) {
    loop {
        if *rx.borrow() != start_epoch {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Cancellation-safe drop guard protecting split write halves (`Tcp`/`WSS`/`QUIC`) during
/// `tokio::select!` / `timeout` / caller cancellation. If dropped while still armed (on error,
/// timeout, or task cancellation), takes the write half out of the mutex (`*guard = None`) and
/// runs `on_abort` so no half-written record can ever corrupt subsequent framing.
pub(crate) struct ActiveWriteGuard<'a, T, F: FnOnce(Option<T>)> {
    guard: MutexGuard<'a, Option<T>>,
    armed: bool,
    on_abort: Option<F>,
}

impl<'a, T, F: FnOnce(Option<T>)> ActiveWriteGuard<'a, T, F> {
    pub(crate) fn new(guard: MutexGuard<'a, Option<T>>, on_abort: F) -> Self {
        Self {
            guard,
            armed: true,
            on_abort: Some(on_abort),
        }
    }

    pub(crate) fn get_mut(&mut self) -> Option<&mut T> {
        self.guard.as_mut()
    }

    pub(crate) fn disarm(mut self) {
        self.armed = false;
        self.on_abort = None;
    }
}

impl<T, F: FnOnce(Option<T>)> Drop for ActiveWriteGuard<'_, T, F> {
    fn drop(&mut self) {
        if self.armed {
            let taken = self.guard.take();
            if let Some(f) = self.on_abort.take() {
                f(taken);
            }
        }
    }
}

/// Canonical ALPN negotiated on QUIC connections with `relay-server`.
pub const RP_QUIC_ALPN: &[u8] = b"rp-quic-v1";

/// Canonical WebSocket endpoint path on `relay-server`.
pub const DEFAULT_WSS_PATH: &str = "/v1/connect";

/// Default total fallback budget (ms) when QUIC is UDP-blocked in `TransportMode::Auto`.
/// Sized to `1500ms` so cross-ocean VPS routes (250-500ms RTT) complete QUIC 1-RTT handshakes
/// cleanly instead of prematurely falling back and pinning `PreferWss` for 10 minutes.
pub const DEFAULT_QUIC_FALLBACK_BUDGET_MS: u64 = 1500;

/// Default delay (ms) before hedging a parallel WSS dial while QUIC is still connecting.
pub const DEFAULT_QUIC_HEDGE_DELAY_MS: u64 = 350;

/// Default hard cutoff (ms) after which `AutoTransport` prefers a ready WSS connection over pending QUIC.
pub const DEFAULT_QUIC_HARD_CUTOFF_MS: u64 = 1200;

/// Default timeout (ms) allowed for a fallback WSS connection to complete even after QUIC is
/// abandoned at [`DEFAULT_QUIC_FALLBACK_BUDGET_MS`].
pub const DEFAULT_WSS_CONNECT_TIMEOUT_MS: u64 = 10_000;

/// Default LAN UDP probe timeout (ms) used by `LanProber::probe_candidates_default`.
pub const DEFAULT_LAN_PROBE_TIMEOUT_MS: u64 = 150;

/// Default RTT threshold (ms) below which direct LAN Media is preferred by `LanProber::probe_candidates_default`.
pub const DEFAULT_LAN_RTT_THRESHOLD_MS: u64 = 5;

/// Aligned P2P/LAN probe timeout (ms) used by `TransportConnectConfig::new` and `SessionConfig::default`.
pub const DEFAULT_P2P_PROBE_TIMEOUT_MS: u64 = 800;

/// Aligned P2P/LAN RTT threshold (ms) below which direct P2P/LAN Media is eligible, keeping clear
/// margin below 156-171ms+ proxied relay RTTs.
pub const DEFAULT_P2P_RTT_THRESHOLD_MS: u64 = 100;

/// Default TTL (seconds) for cached `PreferWss` route decisions (10 minutes).
pub const DEFAULT_ROUTE_CACHE_TTL_SECS: u64 = 600;

/// Active direct P2P/LAN sub-path classification reported to UI and adaptive QoS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DirectPathKind {
    #[default]
    None,
    LanDirect,
    P2pIpv6,
    P2pIpv4,
}

/// Transport selection mode exposed to users and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransportMode {
    #[default]
    Auto,
    ForceWss,
    ForceQuic,
    /// RustDesk-style zero-copy Raw TCP relay (`RPT1`) multiplexed on the relay TCP port,
    /// with automatic P2P/LAN upgrade and transparent WSS fallback for legacy servers/proxies.
    TcpRelay,
    /// Single-port zero-certificate `Noise-IKpsk2` true 0-RTT pure-UDP relay (`<= 1150B` packets).
    NoiseUdp,
}

/// Active transport path kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportKind {
    Wss,
    Quic,
    TcpRelay,
    NoiseUdp,
    WssLanDirect,
    QuicLanDirect,
    TcpLanDirect,
    NoiseUdpLanDirect,
    Mock,
}

/// Message surfaced by `Transport::recv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportMessage {
    /// Opaque outer wire record (`Mode A` or `Mode B` bytes).
    WireRecord(Bytes),
    /// Mid-session or post-registration control-plane notice (`"RR"`) from `relay-server`.
    RelayNotice(RelayReply),
}

/// Telemetry returned synchronously on every `Transport::send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendMetrics {
    pub send_stall_ms: u64,
}

/// Snapshot of lock-free send-stall telemetry for a single channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StallMetrics {
    pub latest_ms: u64,
    pub ema_ms: u64,
    pub peak_ms: u64,
}

/// Lock-free per-channel `send_stall_ms` tracker.
#[derive(Debug, Default)]
pub struct StallTracker {
    latest_ms: AtomicU64,
    ema_ms: AtomicU64,
    peak_ms: AtomicU64,
    initialized: AtomicBool,
}

impl StallTracker {
    /// Creates a zeroed `StallTracker`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a single send+flush duration in milliseconds.
    pub fn record(&self, elapsed_ms: u64) {
        self.latest_ms.store(elapsed_ms, Ordering::Release);
        self.peak_ms.fetch_max(elapsed_ms, Ordering::AcqRel);
        if !self.initialized.swap(true, Ordering::AcqRel) {
            self.ema_ms.store(elapsed_ms, Ordering::Release);
        } else {
            let prev = self.ema_ms.load(Ordering::Acquire);
            let next = (prev.saturating_mul(3).saturating_add(elapsed_ms)) / 4;
            self.ema_ms.store(next, Ordering::Release);
        }
    }

    /// Returns a point-in-time snapshot of `latest_ms`, `ema_ms`, and `peak_ms`.
    pub fn snapshot(&self) -> StallMetrics {
        StallMetrics {
            latest_ms: self.latest_ms.load(Ordering::Acquire),
            ema_ms: self.ema_ms.load(Ordering::Acquire),
            peak_ms: self.peak_ms.load(Ordering::Acquire),
        }
    }

    /// Atomically reads and resets `peak_ms` since the previous call.
    pub fn take_peak_ms(&self) -> u64 {
        self.peak_ms.swap(0, Ordering::AcqRel)
    }
}

/// Configuration for establishing a dual-channel transport session.
#[derive(Debug, Clone)]
pub struct TransportConnectConfig {
    pub role: Role,
    pub room_id: String,
    pub conn_id: u64,
    pub endpoint: RelayEndpointConfig,
    pub mode: TransportMode,
    pub quic_server_name: Option<String>,
    pub quic_fallback_budget_ms: u64,
    pub quic_hedge_delay_ms: u64,
    pub quic_hard_cutoff_ms: u64,
    pub wss_connect_timeout_ms: u64,
    pub lan_probe_timeout_ms: u64,
    pub lan_rtt_threshold_ms: u64,
    pub lan_listen_addr: Option<SocketAddr>,
    pub lan_include_loopback: bool,
    pub lan_direct_tls_sha256: Option<[u8; 32]>,
    pub lan_direct_server_name: Option<String>,
    /// Allows accepting an ephemeral self-signed TLS certificate strictly on RFC1918 / ULA /
    /// loopback private LAN IPs during direct QUIC upgrade (payload remains E2EE + `probe_token` gated).
    pub lan_allow_private_self_signed: bool,
    /// Upgrades `Channel::Control` alongside `Channel::Media` onto a second bi-stream on the
    /// direct LAN QUIC connection for ~1–3ms LAN touch/mouse/RTT latency.
    pub lan_upgrade_control: bool,
    /// RFC 5389 public UDP STUN servers queried in parallel with self-hosted relay STUN.
    pub stun_servers: Vec<String>,
    /// Adaptive RS-FEC parity mode for unreliable UDP media datagrams.
    pub fec_mode: FecMode,
}

impl TransportConnectConfig {
    /// Constructs a `TransportConnectConfig` with canonical timing defaults.
    pub fn new(
        role: Role,
        room_id: impl Into<String>,
        conn_id: u64,
        endpoint: RelayEndpointConfig,
    ) -> Self {
        Self {
            role,
            room_id: room_id.into(),
            conn_id,
            endpoint,
            mode: TransportMode::Auto,
            quic_server_name: None,
            quic_fallback_budget_ms: DEFAULT_QUIC_FALLBACK_BUDGET_MS,
            quic_hedge_delay_ms: DEFAULT_QUIC_HEDGE_DELAY_MS,
            quic_hard_cutoff_ms: DEFAULT_QUIC_HARD_CUTOFF_MS,
            wss_connect_timeout_ms: DEFAULT_WSS_CONNECT_TIMEOUT_MS,
            lan_probe_timeout_ms: DEFAULT_P2P_PROBE_TIMEOUT_MS,
            lan_rtt_threshold_ms: DEFAULT_P2P_RTT_THRESHOLD_MS,
            lan_listen_addr: None,
            lan_include_loopback: false,
            lan_direct_tls_sha256: None,
            lan_direct_server_name: None,
            lan_allow_private_self_signed: false,
            lan_upgrade_control: false,
            stun_servers: crate::stun::default_stun_servers(),
            fec_mode: FecMode::Auto,
        }
    }
}

/// Uniform async dual-channel (`Control` + `Media`) transport abstraction.
///
/// Implementations MUST maintain independent send/receive locks for `Channel::Control`
/// and `Channel::Media` so Media backpressure never stalls Control traffic.
#[async_trait]
pub trait Transport: Send + Sync {
    /// Active transport kind (`Wss`, `Quic`, `WssLanDirect`, `QuicLanDirect`, `Mock`).
    fn kind(&self) -> TransportKind;

    /// Logical connection identifier used in `"RP"` registration.
    fn conn_id(&self) -> u64;

    /// Initial `RelayStatus` returned when registering `Channel::Control`.
    fn initial_control_status(&self) -> RelayStatus;

    /// Explicit non-zero `peer_conn_id` advertised by `relay-server` in the initial `PeerPaired`
    /// reply, if any (used by standby Host `open_media()` to avoid ambiguous `conn_id = 0` binding).
    fn initial_peer_conn_id(&self) -> Option<u64> {
        None
    }

    /// Overrides the `conn_id` sent when opening `Channel::Media` (used by standby Host once
    /// `RelayStatus::PeerPaired` delivers the paired client's explicit `peer_conn_id`).
    fn set_media_conn_id(&self, _conn_id: u64) {}

    /// Returns `true` if `Channel::Media` is currently open.
    fn is_media_open(&self) -> bool;

    /// Sends an outer wire record on `channel`, returning `SendMetrics` (`send_stall_ms`).
    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError>;

    /// Sends a latency-sensitive `Channel::Media` record over unreliable UDP datagrams with
    /// Cauchy RS-FEC when supported by the underlying QUIC transport; falls back to reliable
    /// `send(Channel::Media, record)` otherwise.
    async fn send_media_unreliable(
        &self,
        record: &[u8],
        high_redundancy: bool,
    ) -> Result<SendMetrics, TransportError> {
        let _ = high_redundancy;
        self.send(Channel::Media, record).await
    }

    /// Receives the next wire record or mid-session relay notice on `channel`.
    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError>;

    /// Opens `Channel::Media` on demand (after Control E2EE authentication succeeds).
    async fn open_media(&self) -> Result<(), TransportError>;

    /// Closes `Channel::Media` without closing `Channel::Control`.
    async fn close_media(&self) -> Result<(), TransportError>;

    /// Returns lock-free send-stall telemetry for `channel`.
    fn stall_metrics(&self, channel: Channel) -> StallMetrics;

    /// Atomically reads and resets `peak_ms` for `Channel::Media`.
    fn take_media_peak_stall_ms(&self) -> u64;

    /// Optionally upgrades `Channel::Media` to a direct LAN path from peer `LanCandidates`.
    async fn try_lan_upgrade(
        &self,
        _candidates: LanCandidates,
    ) -> Result<Option<TransportKind>, TransportError> {
        Ok(None)
    }

    /// Optionally upgrades `Channel::Media` to a direct LAN/P2P path using live relay EWMA RTT (ms)
    /// as an adaptive eligibility bound for WAN P2P candidates.
    async fn try_lan_upgrade_with_relay_rtt(
        &self,
        candidates: LanCandidates,
        _relay_ewma_rtt_ms: Option<u32>,
    ) -> Result<Option<TransportKind>, TransportError> {
        self.try_lan_upgrade(candidates).await
    }

    /// Returns the active direct P2P/LAN path class (`None` when flowing exclusively over relay).
    fn direct_path_kind(&self) -> DirectPathKind {
        DirectPathKind::None
    }

    /// Returns `true` when `Channel::Control` is currently active over a direct P2P/LAN bi-stream.
    fn direct_control_active(&self) -> bool {
        false
    }

    /// Tears down any active direct P2P/LAN channel cleanly and reverts back to inner relay.
    async fn revert_direct_to_relay(&self) {}

    /// Returns local `LanCandidates` to advertise over the encrypted Control channel, if any.
    fn local_lan_candidates(&self) -> Option<LanCandidates> {
        None
    }

    /// Asynchronously discovers local direct P2P/LAN candidates (including optional self-hosted
    /// STUN reflection via the configured relay QUIC UDP port) before advertising `LanCandidates`.
    async fn discover_local_lan_candidates(&self) -> Option<LanCandidates> {
        self.local_lan_candidates()
    }

    /// Waits until `self.kind()` differs from `current` and returns the new `TransportKind`.
    async fn wait_kind_change(&self, _current: TransportKind) -> TransportKind {
        std::future::pending().await
    }

    /// Sends a lightweight transport-layer keepalive probe on `Channel::Control` (no-op by default).
    async fn send_keepalive(&self) -> Result<(), TransportError> {
        Ok(())
    }

    /// Signals measured downstream media packet loss (e.g., from `RequestIdr(PacketLoss)`) so
    /// adaptive FEC transports can escalate parity immediately without waiting for rolling loss windows.
    fn notify_media_packet_loss(&self) {}

    /// Gracefully shuts down both `Control` and `Media` channels.
    async fn close(&self) -> Result<(), TransportError>;
}

/// Connector factory producing a `Control`-registered `Transport`.
#[async_trait]
pub trait TransportConnector: Send + Sync {
    async fn connect_control(
        &self,
        config: TransportConnectConfig,
    ) -> Result<Box<dyn Transport>, TransportError>;

    /// Clears any cached route decisions (e.g. `PreferWss`) on network handover or explicit reconnect.
    fn clear_route_cache(&self) {}
}
