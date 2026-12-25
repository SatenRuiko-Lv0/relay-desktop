use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot, watch, Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use core_proto::{
    encode_cleartext, handle_vps_key_enroll, AuthReject, AuthRejectCode, Channel, Direction, Frame,
    FramePayload, HostAuthHandshake, IdentityKeypair, LanCandidates, PairResponse, PairingBundle,
    RelayEndpointConfig, RelayStatus, Role, TrustStore, TrustedDevice,
};
use core_transport::traits::{DEFAULT_P2P_PROBE_TIMEOUT_MS, DEFAULT_P2P_RTT_THRESHOLD_MS};
use core_transport::{
    DirectPathKind, SendMetrics, StallMetrics, Transport, TransportConnectConfig,
    TransportConnector, TransportError, TransportKind, TransportMessage, TransportMode,
};

use crate::config::{SessionConfig, TrustStoreRepository};
use crate::error::ClientError;
use crate::heartbeat::HeartbeatTracker;
use crate::pairing::{current_unix_ms, current_unix_sec, wait_for_peer_paired, HostPairingManager};
use crate::session::{
    clear_stats_transport, decode_pre_auth_control, extract_aead_nonce, extract_media_wire_record,
    extract_wire_record, handle_p2p_refresh_candidates, handle_p2p_set_enabled,
    is_lan_direct_kind, live_ewma_rtt_ms, send_critical_event, spawn_lan_relay_keepalive_task,
    stop_writer_task, sync_stats_direct_fields, wait_watch_true, AeadSession, InputEvent,
    LanUpgradeCoordinator, P2pRefreshState, SessionCommand, SessionEvent, SessionHandle,
    SessionState, SessionStats, LAN_FALLBACK_REPLAY_GRACE,
};

/// Acceptor abstraction yielding Control-registered incoming client connections for Host.
///
/// Implementations may bridge via `relay-server` standby slots or in-memory test switchboards.
#[async_trait]
pub trait HostTransportAcceptor: Send + Sync {
    async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError>;

    /// Returns the relay token associated with this acceptor when backed by a relay endpoint,
    /// enabling Host VPS-Key auto-enrollment to derive its HKDF secret from `relay_token`.
    fn relay_token(&self) -> Option<&str> {
        None
    }
}

/// Wrapper ensuring `initial_control_status()` reports `RelayStatus::PeerPaired`
/// once [`RelayHostAcceptor::accept_control`] has waited for peer pairing.
struct PairedHostTransport {
    inner: Box<dyn Transport>,
}

#[async_trait]
impl Transport for PairedHostTransport {
    fn kind(&self) -> TransportKind {
        self.inner.kind()
    }

    fn conn_id(&self) -> u64 {
        self.inner.conn_id()
    }

    fn initial_control_status(&self) -> RelayStatus {
        // `RelayHostAcceptor::accept_control` waits until `PeerPaired` before returning.
        RelayStatus::PeerPaired
    }

    fn initial_peer_conn_id(&self) -> Option<u64> {
        self.inner.initial_peer_conn_id()
    }

    fn set_media_conn_id(&self, conn_id: u64) {
        self.inner.set_media_conn_id(conn_id);
    }

    fn is_media_open(&self) -> bool {
        self.inner.is_media_open()
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        self.inner.send(channel, record).await
    }

    async fn send_media_unreliable(
        &self,
        record: &[u8],
        high_redundancy: bool,
    ) -> Result<SendMetrics, TransportError> {
        self.inner.send_media_unreliable(record, high_redundancy).await
    }

    fn notify_media_packet_loss(&self) {
        self.inner.notify_media_packet_loss();
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        self.inner.recv(channel).await
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        self.inner.open_media().await
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        self.inner.close_media().await
    }

    fn stall_metrics(&self, channel: Channel) -> StallMetrics {
        self.inner.stall_metrics(channel)
    }

    fn take_media_peak_stall_ms(&self) -> u64 {
        self.inner.take_media_peak_stall_ms()
    }

    async fn try_lan_upgrade(
        &self,
        candidates: LanCandidates,
    ) -> Result<Option<TransportKind>, TransportError> {
        self.inner.try_lan_upgrade(candidates).await
    }

    async fn try_lan_upgrade_with_relay_rtt(
        &self,
        candidates: LanCandidates,
        relay_ewma_rtt_ms: Option<u32>,
    ) -> Result<Option<TransportKind>, TransportError> {
        self.inner
            .try_lan_upgrade_with_relay_rtt(candidates, relay_ewma_rtt_ms)
            .await
    }

    fn direct_path_kind(&self) -> DirectPathKind {
        self.inner.direct_path_kind()
    }

    fn direct_control_active(&self) -> bool {
        self.inner.direct_control_active()
    }

    async fn revert_direct_to_relay(&self) {
        self.inner.revert_direct_to_relay().await;
    }

    fn local_lan_candidates(&self) -> Option<LanCandidates> {
        self.inner.local_lan_candidates()
    }

    async fn discover_local_lan_candidates(&self) -> Option<LanCandidates> {
        self.inner.discover_local_lan_candidates().await
    }

    async fn wait_kind_change(&self, current: TransportKind) -> TransportKind {
        self.inner.wait_kind_change(current).await
    }

    async fn send_keepalive(&self) -> Result<(), TransportError> {
        self.inner.send_keepalive().await
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.inner.close().await
    }
}

/// Relay-backed standby acceptor opening `Role::Host` `Channel::Control` connections
/// (`conn_id = 0` or incrementing) via a [`TransportConnector`].
///
/// Enforces at most one *unpaired waiting* `conn_id = 0` standby registration at a time via a
/// `Semaphore(1)` permit held only until `RelayStatus::PeerPaired` is observed (released as soon
/// as [`RelayHostAcceptor::accept_control`] returns [`PairedHostTransport`] so `run_host_manager`
/// can immediately register a fresh live standby while an active client is streaming, matching
/// `RelayHub` T4-09 Live Standby Pairing without `ReplacedByNewSession` self-kicks).
pub struct RelayHostAcceptor {
    room_id: String,
    endpoint: RelayEndpointConfig,
    connector: Arc<dyn TransportConnector>,
    mode: RwLock<TransportMode>,
    use_zero_conn_id: bool,
    next_conn_id: std::sync::atomic::AtomicU64,
    standby_gate: Arc<Semaphore>,
    lan_listen_addr: RwLock<Option<SocketAddr>>,
    lan_include_loopback: std::sync::atomic::AtomicBool,
    lan_direct_tls_sha256: RwLock<Option<[u8; 32]>>,
    lan_direct_server_name: RwLock<Option<String>>,
    lan_probe_timeout_ms: AtomicU64,
    lan_rtt_threshold_ms: AtomicU64,
    lan_allow_private_self_signed: std::sync::atomic::AtomicBool,
    lan_upgrade_control: std::sync::atomic::AtomicBool,
    stun_servers: RwLock<Vec<String>>,
    fec_mode: RwLock<core_proto::FecMode>,
}

impl RelayHostAcceptor {
    pub fn new(
        room_id: impl Into<String>,
        endpoint: RelayEndpointConfig,
        connector: Arc<dyn TransportConnector>,
        mode: TransportMode,
    ) -> Self {
        Self {
            room_id: room_id.into(),
            endpoint,
            connector,
            mode: RwLock::new(mode),
            use_zero_conn_id: true,
            next_conn_id: std::sync::atomic::AtomicU64::new(1),
            standby_gate: Arc::new(Semaphore::new(1)),
            lan_listen_addr: RwLock::new(None),
            lan_include_loopback: std::sync::atomic::AtomicBool::new(false),
            lan_direct_tls_sha256: RwLock::new(None),
            lan_direct_server_name: RwLock::new(None),
            lan_probe_timeout_ms: AtomicU64::new(DEFAULT_P2P_PROBE_TIMEOUT_MS),
            lan_rtt_threshold_ms: AtomicU64::new(DEFAULT_P2P_RTT_THRESHOLD_MS),
            lan_allow_private_self_signed: std::sync::atomic::AtomicBool::new(true),
            lan_upgrade_control: std::sync::atomic::AtomicBool::new(true),
            stun_servers: RwLock::new(core_transport::default_stun_servers()),
            fec_mode: RwLock::new(core_proto::FecMode::Auto),
        }
    }

    pub fn with_fec_mode(self, fec_mode: core_proto::FecMode) -> Self {
        *self.fec_mode.write().unwrap() = fec_mode;
        self
    }

    pub fn with_stun_servers(self, stun_servers: Vec<String>) -> Self {
        *self.stun_servers.write().unwrap() = stun_servers;
        self
    }

    pub fn with_lan_config(
        self,
        listen_addr: Option<SocketAddr>,
        include_loopback: bool,
        tls_sha256: Option<[u8; 32]>,
        server_name: Option<String>,
    ) -> Self {
        *self.lan_listen_addr.write().unwrap() = listen_addr;
        self.lan_include_loopback
            .store(include_loopback, std::sync::atomic::Ordering::Release);
        *self.lan_direct_tls_sha256.write().unwrap() = tls_sha256;
        *self.lan_direct_server_name.write().unwrap() = server_name;
        self
    }

    pub fn set_mode(&self, mode: TransportMode) {
        *self.mode.write().unwrap() = mode;
    }
}

fn jittered_accept_backoff(attempt: u32) -> Duration {
    const BASE: Duration = Duration::from_millis(250);
    const CAP: Duration = Duration::from_secs(30);
    let shift = attempt.min(10);
    let exp = BASE.saturating_mul(1u32 << shift).min(CAP);
    let max_jitter = (exp.as_millis() as u64 / 4).max(1);
    let jitter_ms = rand::random::<u64>() % max_jitter;
    exp.saturating_add(Duration::from_millis(jitter_ms)).min(CAP)
}

#[async_trait]
impl HostTransportAcceptor for RelayHostAcceptor {
    fn relay_token(&self) -> Option<&str> {
        Some(&self.endpoint.relay_token)
    }

    async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
        let permit = if self.use_zero_conn_id {
            Some(
                Arc::clone(&self.standby_gate)
                    .acquire_owned()
                    .await
                    .map_err(|_| ClientError::Closed)?,
            )
        } else {
            None
        };

        let mut retry_attempt: u32 = 0;
        loop {
            let conn_id = if self.use_zero_conn_id {
                0
            } else {
                self.next_conn_id
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            };
            let mut tcfg = TransportConnectConfig::new(
                Role::Host,
                self.room_id.clone(),
                conn_id,
                self.endpoint.clone(),
            );
            let requested_mode = *self.mode.read().unwrap();
            tcfg.mode = if self.endpoint.is_noise_udp() {
                if requested_mode == TransportMode::NoiseUdp {
                    TransportMode::NoiseUdp
                } else {
                    TransportMode::Auto
                }
            } else {
                requested_mode
            };
            tcfg.lan_listen_addr = *self.lan_listen_addr.read().unwrap();
            tcfg.lan_include_loopback = self
                .lan_include_loopback
                .load(std::sync::atomic::Ordering::Acquire);
            tcfg.lan_direct_tls_sha256 = *self.lan_direct_tls_sha256.read().unwrap();
            tcfg.lan_direct_server_name = self.lan_direct_server_name.read().unwrap().clone();
            tcfg.lan_probe_timeout_ms = self.lan_probe_timeout_ms.load(Ordering::Acquire);
            tcfg.lan_rtt_threshold_ms = self.lan_rtt_threshold_ms.load(Ordering::Acquire);
            tcfg.lan_allow_private_self_signed =
                self.lan_allow_private_self_signed.load(Ordering::Acquire);
            tcfg.lan_upgrade_control = self.lan_upgrade_control.load(Ordering::Acquire);
            tcfg.stun_servers = self.stun_servers.read().unwrap().clone();
            tcfg.fec_mode = *self.fec_mode.read().unwrap();

            let transport = match self.connector.connect_control(tcfg).await {
                Ok(t) => t,
                Err(
                    e @ (TransportError::RelayAuthRejected { .. }
                    | TransportError::InvalidConfig(_)
                    | TransportError::InsecureNonLocalRejected(_)),
                ) => return Err(e.into()),
                Err(_) => {
                    let delay = jittered_accept_backoff(retry_attempt);
                    retry_attempt = retry_attempt.saturating_add(1);
                    tokio::time::sleep(delay).await;
                    continue;
                }
            };
            let connected_at = std::time::Instant::now();

            if transport.initial_control_status() == RelayStatus::RegisteredWaiting {
                let mut keepalive = tokio::time::interval(Duration::from_secs(20));
                keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                keepalive.tick().await; // consume immediate tick
                let paired = loop {
                    let msg_res = tokio::select! {
                        biased;
                        r = transport.recv(Channel::Control) => r,
                        _ = keepalive.tick() => {
                            if !matches!(
                                tokio::time::timeout(
                                    Duration::from_secs(5),
                                    transport.send_keepalive(),
                                )
                                .await,
                                Ok(Ok(()))
                            ) {
                                let _ = transport.close().await;
                                if connected_at.elapsed() >= Duration::from_secs(5) {
                                    retry_attempt = 0;
                                }
                                let delay = jittered_accept_backoff(retry_attempt);
                                retry_attempt = retry_attempt.saturating_add(1);
                                tokio::time::sleep(delay).await;
                                break false;
                            }
                            continue;
                        }
                    };
                    match msg_res {
                        Ok(TransportMessage::RelayNotice(rr)) => match rr.status {
                            RelayStatus::PeerPaired => {
                                if let Some(cid) = rr.peer_conn_id() {
                                    transport.set_media_conn_id(cid);
                                }
                                break true;
                            }
                            RelayStatus::RegisteredWaiting | RelayStatus::MediaBound => continue,
                            RelayStatus::AuthRejected => {
                                let _ = transport.close().await;
                                return Err(ClientError::RelayAuthRejected(rr.reason));
                            }
                            RelayStatus::PeerDisconnected | RelayStatus::ReplacedByNewSession => {
                                let _ = transport.close().await;
                                if connected_at.elapsed() >= Duration::from_secs(5) {
                                    retry_attempt = 0;
                                }
                                let delay = jittered_accept_backoff(retry_attempt);
                                retry_attempt = retry_attempt.saturating_add(1);
                                tokio::time::sleep(delay).await;
                                break false;
                            }
                        },
                        Ok(TransportMessage::WireRecord(_)) | Err(_) => {
                            let _ = transport.close().await;
                            if connected_at.elapsed() >= Duration::from_secs(5) {
                                retry_attempt = 0;
                            }
                            let delay = jittered_accept_backoff(retry_attempt);
                            retry_attempt = retry_attempt.saturating_add(1);
                            tokio::time::sleep(delay).await;
                            break false;
                        }
                    }
                };
                if !paired {
                    continue;
                }
            } else if let Some(cid) = transport.initial_peer_conn_id() {
                transport.set_media_conn_id(cid);
            }

            drop(permit);
            return Ok(Box::new(PairedHostTransport { inner: transport }));
        }
    }
}

enum ActiveControlSignal {
    Replace,
    Revoke(AuthReject),
    Shutdown,
}

struct ActiveHostClient {
    session_uid: u64,
    device_id: String,
    device_name: String,
    is_preview: Arc<AtomicBool>,
    cmd_tx: mpsc::Sender<SessionCommand>,
    signal_tx: mpsc::Sender<ActiveControlSignal>,
}

/// Shared state across the Host acceptor and active client tasks.
///
/// Strict lock acquisition DAG (NEVER invert):
/// `trust_write_mu -> trust_store -> pairing_mgr -> active_client -> stats`
struct HostShared {
    room_id: String,
    host_identity: IdentityKeypair,
    trust_repo: Arc<dyn TrustStoreRepository>,
    trust_write_mu: Mutex<()>,
    trust_store: RwLock<TrustStore>,
    pairing_mgr: Mutex<HostPairingManager>,
    active_client: Mutex<Option<ActiveHostClient>>,
    pending_interactive_auths: Mutex<usize>,
    next_session_uid: AtomicU64,
    latest_auth_uid: AtomicU64,
    fence_tx: mpsc::Sender<oneshot::Sender<()>>,
    event_tx: mpsc::Sender<SessionEvent>,
    state_tx: watch::Sender<SessionState>,
    stats: Arc<RwLock<SessionStats>>,
    config: SessionConfig,
    p2p_enabled: AtomicBool,
    vps_enroll_relay_token: Option<String>,
}

/// Control handle for `host-windows` / tests to manage pairing, device revocation,
/// media/cursor/clipboard transmission, and graceful shutdown.
#[derive(Clone)]
pub struct HostHandle {
    session: SessionHandle,
    shared: Arc<HostShared>,
    shutdown_tx: watch::Sender<bool>,
}

impl HostHandle {
    pub fn session(&self) -> &SessionHandle {
        &self.session
    }

    pub fn state(&self) -> SessionState {
        self.session.state()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<SessionState> {
        self.session.subscribe_state()
    }

    pub fn stats(&self) -> SessionStats {
        self.session.stats()
    }

    /// Creates a new one-time pairing session (`5-min` TTL, `5` attempts max) and returns `(rp-pair:// URI, bundle)`.
    pub fn create_pairing_session(
        &self,
        relay_config: RelayEndpointConfig,
    ) -> Result<(String, PairingBundle), ClientError> {
        self.create_pairing_session_at(relay_config, current_unix_ms())
    }

    /// Creates a new random pairing session anchored at an explicit `now_ms` timestamp.
    pub fn create_pairing_session_at(
        &self,
        relay_config: RelayEndpointConfig,
        now_ms: u64,
    ) -> Result<(String, PairingBundle), ClientError> {
        self.shared
            .pairing_mgr
            .lock()
            .unwrap()
            .create_pairing_session(relay_config, now_ms)
    }

    /// Creates a pairing session with an explicit `[A-Z0-9]{6,8}` code anchored at `now_ms`.
    pub fn create_pairing_session_with_code(
        &self,
        code: String,
        relay_config: RelayEndpointConfig,
        now_ms: u64,
    ) -> Result<(String, PairingBundle), ClientError> {
        self.shared
            .pairing_mgr
            .lock()
            .unwrap()
            .create_pairing_session_with_code(code, relay_config, now_ms)
    }

    /// Lists all devices in the persistent `TrustStore`.
    pub fn list_trusted_devices(&self) -> Vec<TrustedDevice> {
        self.shared
            .trust_store
            .read()
            .unwrap()
            .list()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Revokes `device_id`: persists `revoked = true` in `TrustStoreRepository` BEFORE
    /// committing in-memory `TrustStore`, and atomically extracts any active session for
    /// `device_id` under `trust_write_mu -> trust_store -> active_client`, then sends
    /// `AuthReject(DeviceRevoked)` and terminates it.
    pub async fn revoke_device(&self, device_id: &str) -> Result<bool, ClientError> {
        let (existed, active_to_kick) = {
            let _w = self.shared.trust_write_mu.lock().unwrap();
            let mut next_store = self.shared.trust_store.read().unwrap().clone();
            let changed = next_store.revoke(device_id);
            self.shared.trust_repo.save_trust_store(&next_store)?;
            let mut store = self.shared.trust_store.write().unwrap();
            *store = next_store;
            let kicked = {
                let mut active = self.shared.active_client.lock().unwrap();
                if active
                    .as_ref()
                    .is_some_and(|a| a.device_id == device_id)
                {
                    active.take()
                } else {
                    None
                }
            };
            (changed, kicked)
        };

        if let Some(client) = active_to_kick {
            let _ = client
                .signal_tx
                .try_send(ActiveControlSignal::Revoke(AuthReject {
                    code: AuthRejectCode::DeviceRevoked,
                    reason: "device has been revoked by host".into(),
                }));
            send_critical_event(
                &self.shared.event_tx,
                SessionEvent::DeviceRevoked {
                    device_id: device_id.to_owned(),
                },
            )
            .await;
            let _ = self.shared.state_tx.send(SessionState::Disconnected);
            send_critical_event(
                &self.shared.event_tx,
                SessionEvent::StateChanged(SessionState::Disconnected),
            )
            .await;
        }

        Ok(existed)
    }

    /// Returns `(device_id, device_name)` of the currently connected client, if any.
    pub fn active_client_info(&self) -> Option<(String, String)> {
        self.shared
            .active_client
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| (c.device_id.clone(), c.device_name.clone()))
    }

    /// Disconnects the currently active client session without revoking/blocking the device.
    pub async fn kick_active_client(&self) -> bool {
        let active = self.shared.active_client.lock().unwrap().take();
        if let Some(client) = active {
            let _ = client.signal_tx.try_send(ActiveControlSignal::Shutdown);
            let _ = self.shared.state_tx.send(SessionState::Disconnected);
            send_critical_event(
                &self.shared.event_tx,
                SessionEvent::StateChanged(SessionState::Disconnected),
            )
            .await;
            true
        } else {
            false
        }
    }

    /// Re-enables (unblocks) a previously revoked device in `TrustStore`.
    pub fn unrevoke_device(&self, device_id: &str) -> Result<bool, ClientError> {
        let _w = self.shared.trust_write_mu.lock().unwrap();
        let mut next_store = self.shared.trust_store.read().unwrap().clone();
        let changed = next_store.unrevoke(device_id);
        if changed {
            self.shared.trust_repo.save_trust_store(&next_store)?;
            *self.shared.trust_store.write().unwrap() = next_store;
        }
        Ok(changed)
    }

    /// Completely removes a device from `TrustStore` and kicks it if currently active.
    pub async fn remove_device(&self, device_id: &str) -> Result<bool, ClientError> {
        let (removed, active_to_kick) = {
            let _w = self.shared.trust_write_mu.lock().unwrap();
            let mut next_store = self.shared.trust_store.read().unwrap().clone();
            let removed = next_store.remove(device_id).is_some();
            if removed {
                self.shared.trust_repo.save_trust_store(&next_store)?;
                *self.shared.trust_store.write().unwrap() = next_store;
            }
            let kicked = {
                let mut active = self.shared.active_client.lock().unwrap();
                if active
                    .as_ref()
                    .is_some_and(|a| a.device_id == device_id)
                {
                    active.take()
                } else {
                    None
                }
            };
            (removed, kicked)
        };

        if let Some(client) = active_to_kick {
            let _ = client
                .signal_tx
                .try_send(ActiveControlSignal::Revoke(AuthReject {
                    code: AuthRejectCode::DeviceRevoked,
                    reason: "device removed by host".into(),
                }));
            let _ = self.shared.state_tx.send(SessionState::Disconnected);
            send_critical_event(
                &self.shared.event_tx,
                SessionEvent::StateChanged(SessionState::Disconnected),
            )
            .await;
        }
        Ok(removed)
    }

    /// Synchronously signals the host manager, acceptor, and active client to shut down.
    /// Safe to invoke from `Drop` without blocking or entering a Tokio runtime.
    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(client) = self
            .shared
            .active_client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = client.signal_tx.try_send(ActiveControlSignal::Shutdown);
        }
        let _ = self.session.cmd_tx.try_send(SessionCommand::Disconnect);
    }

    /// Shuts down the host acceptor and any active client session.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.session.disconnect().await;
    }
}

/// Host-side session manager supporting:
/// - Standby/concurrent Control connection acceptance without interrupting active clients
/// - First-time pairing (`PAIR_REQUEST`/`PAIR_RESPONSE`) updating `TrustStoreRepository`
/// - 2-RTT E2EE auth (`AuthHello` -> `AuthChallenge` -> `AuthConfirm`)
/// - Exclusive session replacement **ONLY after** the new client completes `AuthConfirm`
/// - Immediate `revoke_device` active kick + future handshake rejection
pub struct HostSessionManager;

impl HostSessionManager {
    pub fn start(
        room_id: impl Into<String>,
        host_identity: IdentityKeypair,
        trust_repo: Arc<dyn TrustStoreRepository>,
        acceptor: Arc<dyn HostTransportAcceptor>,
        config: SessionConfig,
    ) -> Result<(HostHandle, mpsc::Receiver<SessionEvent>, JoinHandle<()>), ClientError> {
        let initial_store = trust_repo.load_trust_store()?;
        let room_id = room_id.into();
        let (cmd_tx, cmd_rx) = mpsc::channel(128);
        let (fence_tx, fence_rx) = mpsc::channel(32);
        let (event_tx, event_rx) = mpsc::channel(512);
        let (state_tx, state_rx) = watch::channel(SessionState::Disconnected);
        let stats = Arc::new(RwLock::new(SessionStats::default()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let _keep_shutdown_rx = shutdown_rx.clone();

        let vps_enroll_relay_token = config
            .vps_enroll_relay_token
            .clone()
            .or_else(|| acceptor.relay_token().map(str::to_owned));

        let shared = Arc::new(HostShared {
            room_id: room_id.clone(),
            pairing_mgr: Mutex::new(HostPairingManager::new(room_id, host_identity.clone())),
            host_identity,
            trust_repo,
            trust_write_mu: Mutex::new(()),
            trust_store: RwLock::new(initial_store),
            active_client: Mutex::new(None),
            pending_interactive_auths: Mutex::new(0),
            next_session_uid: AtomicU64::new(1),
            latest_auth_uid: AtomicU64::new(0),
            fence_tx,
            event_tx,
            state_tx,
            stats: Arc::clone(&stats),
            p2p_enabled: AtomicBool::new(config.enable_lan_probe),
            config,
            vps_enroll_relay_token,
        });

        let session = SessionHandle {
            cmd_tx,
            state_rx,
            stats,
        };
        let handle = HostHandle {
            session,
            shared: Arc::clone(&shared),
            shutdown_tx,
        };

        let task = tokio::spawn(run_host_manager(
            shared,
            acceptor,
            cmd_rx,
            fence_rx,
            shutdown_rx,
            _keep_shutdown_rx,
        ));

        Ok((handle, event_rx, task))
    }
}

async fn run_host_manager(
    shared: Arc<HostShared>,
    acceptor: Arc<dyn HostTransportAcceptor>,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    mut fence_rx: mpsc::Receiver<oneshot::Sender<()>>,
    mut shutdown_rx: watch::Receiver<bool>,
    _keep_shutdown_rx: watch::Receiver<bool>,
) {
    // Router task forwarding SessionHandle commands to whichever client is currently active.
    let shared_router = Arc::clone(&shared);
    let mut router_shutdown = shutdown_rx.clone();
    let router_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut router_shutdown) => break,
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break; };
                    match cmd {
                        SessionCommand::Disconnect => {
                            let active = shared_router.active_client.lock().unwrap().take();
                            if let Some(c) = active {
                                let _ = c.signal_tx.try_send(ActiveControlSignal::Shutdown);
                            }
                            let _ = shared_router.state_tx.send(SessionState::Disconnected);
                            send_critical_event(
                                &shared_router.event_tx,
                                SessionEvent::StateChanged(SessionState::Disconnected),
                            )
                            .await;
                            break;
                        }
                        other => {
                            if let SessionCommand::SetP2pEnabled(enabled) = other {
                                shared_router.p2p_enabled.store(enabled, Ordering::Release);
                            }
                            let maybe_tx = shared_router
                                .active_client
                                .lock()
                                .unwrap()
                                .as_ref()
                                .map(|c| c.cmd_tx.clone());
                            if let Some(tx) = maybe_tx {
                                match tx.try_send(other) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(cmd)) => match cmd {
                                        SessionCommand::SendControl { reply, .. }
                                        | SessionCommand::SendMedia { reply, .. } => {
                                            let _ = reply.send(Err(ClientError::Transport(
                                                "active host session command queue full (backpressure)".into(),
                                            )));
                                        }
                                        SessionCommand::SwitchTransportMode(_)
                                        | SessionCommand::SetP2pEnabled(_)
                                        | SessionCommand::RefreshP2pCandidates
                                        | SessionCommand::Disconnect => {}
                                    },
                                    Err(mpsc::error::TrySendError::Closed(cmd)) => match cmd {
                                        SessionCommand::SendControl { reply, .. }
                                        | SessionCommand::SendMedia { reply, .. } => {
                                            let _ = reply.send(Err(ClientError::Closed));
                                        }
                                        SessionCommand::SwitchTransportMode(_)
                                        | SessionCommand::SetP2pEnabled(_)
                                        | SessionCommand::RefreshP2pCandidates
                                        | SessionCommand::Disconnect => {}
                                    },
                                }
                            } else {
                                match other {
                                    SessionCommand::SendControl { reply, .. }
                                    | SessionCommand::SendMedia { reply, .. } => {
                                        let _ = reply.send(Err(ClientError::NotConnected));
                                    }
                                    SessionCommand::SwitchTransportMode(_)
                                    | SessionCommand::SetP2pEnabled(_)
                                    | SessionCommand::RefreshP2pCandidates
                                    | SessionCommand::Disconnect => {}
                                }
                            }
                        }
                    }
                }
                ack = fence_rx.recv() => {
                    if let Some(tx) = ack {
                        let _ = tx.send(());
                    }
                }
            }
        }
    });

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let accepted = tokio::select! {
            biased;
            _ = wait_watch_true(&mut shutdown_rx) => break,
            acc = acceptor.accept_control() => acc,
        };

        let transport = match accepted {
            Ok(t) => t,
            Err(
                ClientError::Closed
                | ClientError::InvalidConfig(_)
                | ClientError::RelayAuthRejected(_),
            ) => break,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };

        let shared_conn = Arc::clone(&shared);
        let conn_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            handle_pending_host_connection(shared_conn, transport, conn_shutdown).await;
        });
    }

    let active = shared.active_client.lock().unwrap().take();
    if let Some(c) = active {
        let _ = c.signal_tx.try_send(ActiveControlSignal::Shutdown);
    }
    router_task.abort();
}

enum PreAuthRecv {
    Frame(Box<core_proto::Frame>),
    PromotedPeerPaired,
}

const CONTROL_PROMOTION_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostLoopExit {
    PeerDisconnectedOnControl,
    Other,
}

async fn drain_control_for_peer_disconnect(
    transport: &dyn Transport,
    timeout: Duration,
    signal_rx: &mut mpsc::Receiver<ActiveControlSignal>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> HostLoopExit {
    let deadline = Instant::now() + timeout;
    loop {
        if *shutdown_rx.borrow() {
            return HostLoopExit::Other;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return HostLoopExit::Other;
        }
        let msg = tokio::select! {
            biased;
            _ = signal_rx.recv() => {
                return HostLoopExit::Other;
            }
            _ = wait_watch_true(shutdown_rx) => {
                return HostLoopExit::Other;
            }
            r = tokio::time::timeout(remaining, transport.recv(Channel::Control)) => {
                match r {
                    Ok(Ok(msg)) => msg,
                    Ok(Err(_)) | Err(_) => return HostLoopExit::Other,
                }
            }
        };

        match msg {
            TransportMessage::RelayNotice(reply) => match reply.status {
                RelayStatus::PeerDisconnected => return HostLoopExit::PeerDisconnectedOnControl,
                RelayStatus::RegisteredWaiting | RelayStatus::MediaBound => continue,
                RelayStatus::PeerPaired
                | RelayStatus::AuthRejected
                | RelayStatus::ReplacedByNewSession => return HostLoopExit::Other,
            },
            TransportMessage::WireRecord(_bytes) => {
                // Skip any pre-disconnect client control frame queued ahead of `PeerDisconnected`.
                continue;
            }
        }
    }
}

async fn wait_for_promoted_peer_paired(
    transport: &dyn Transport,
    timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), ClientError> {
    tokio::select! {
        biased;
        _ = wait_watch_true(shutdown_rx) => Err(ClientError::Closed),
        r = tokio::time::timeout(timeout, async {
            loop {
                match transport.recv(Channel::Control).await? {
                    TransportMessage::RelayNotice(reply) => match reply.status {
                        RelayStatus::PeerPaired => {
                            if let Some(cid) = reply.peer_conn_id() {
                                transport.set_media_conn_id(cid);
                            }
                            return Ok(());
                        }
                        RelayStatus::RegisteredWaiting
                        | RelayStatus::MediaBound
                        | RelayStatus::PeerDisconnected => continue,
                        RelayStatus::AuthRejected => {
                            return Err(ClientError::RelayAuthRejected(reply.reason));
                        }
                        RelayStatus::ReplacedByNewSession => {
                            return Err(ClientError::ReplacedByNewSession);
                        }
                    },
                    TransportMessage::WireRecord(_) => {
                        return Err(ClientError::Transport(
                            "received wire record while waiting for promoted PeerPaired".into(),
                        ));
                    }
                }
            }
        }) => r.map_err(|_| ClientError::HandshakeTimeout)?,
    }
}

async fn recv_pre_auth_control(
    transport: &dyn Transport,
    timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<PreAuthRecv, ClientError> {
    let deadline = Instant::now() + timeout;
    loop {
        if *shutdown_rx.borrow() {
            return Err(ClientError::Closed);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::HandshakeTimeout);
        }
        let msg = tokio::select! {
            biased;
            _ = wait_watch_true(shutdown_rx) => {
                return Err(ClientError::Closed);
            }
            r = tokio::time::timeout(remaining, transport.recv(Channel::Control)) => {
                r.map_err(|_| ClientError::HandshakeTimeout)??
            }
        };

        match msg {
            TransportMessage::WireRecord(bytes) => {
                return decode_pre_auth_control(&bytes).map(|f| PreAuthRecv::Frame(Box::new(f)));
            }
            TransportMessage::RelayNotice(reply) => match reply.status {
                RelayStatus::PeerPaired => {
                    if let Some(cid) = reply.peer_conn_id() {
                        transport.set_media_conn_id(cid);
                    }
                    continue;
                }
                RelayStatus::RegisteredWaiting | RelayStatus::MediaBound => continue,
                RelayStatus::PeerDisconnected => {
                    // `RelayHub` may synchronously promote a pending hedged client onto this
                    // standby Host socket (`PeerDisconnected` followed immediately by `PeerPaired`).
                    // Wait briefly for `PeerPaired` (or immediate socket close if none pending).
                    let promote_wait = timeout.min(Duration::from_secs(2));
                    wait_for_promoted_peer_paired(transport, promote_wait, shutdown_rx).await?;
                    return Ok(PreAuthRecv::PromotedPeerPaired);
                }
                RelayStatus::AuthRejected => {
                    return Err(ClientError::RelayAuthRejected(reply.reason));
                }
                RelayStatus::ReplacedByNewSession => {
                    return Err(ClientError::ReplacedByNewSession);
                }
            },
        }
    }
}

async fn handle_pending_host_connection(
    shared: Arc<HostShared>,
    transport: Box<dyn Transport>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let transport: Arc<dyn Transport> = Arc::from(transport);
    if transport.initial_control_status() == RelayStatus::RegisteredWaiting {
        let wait_res = tokio::select! {
            biased;
            _ = wait_watch_true(&mut shutdown_rx) => Err(ClientError::Closed),
            r = wait_for_peer_paired(transport.as_ref(), shared.config.peer_wait_timeout) => r,
        };
        if wait_res.is_err() {
            let _ = transport.close().await;
            return;
        }
    } else if let Some(cid) = transport.initial_peer_conn_id() {
        transport.set_media_conn_id(cid);
    }

    'session_loop: loop {
        // Pre-auth Mode A loop (supports PairRequest -> PairResponse and AuthHello -> AuthChallenge -> AuthConfirm).
        // Note: NONE of this touches `shared.active_client` until `AuthConfirm` is verified!
        let auth_result = 'pre_auth: loop {
            let frame = match recv_pre_auth_control(
                transport.as_ref(),
                shared.config.handshake_timeout,
                &mut shutdown_rx,
            )
            .await
            {
                Ok(PreAuthRecv::Frame(f)) => f,
                Ok(PreAuthRecv::PromotedPeerPaired) => continue 'pre_auth,
                Err(_) => {
                    let _ = transport.close().await;
                    return;
                }
            };

            match frame.payload {
                FramePayload::PairRequest(req) => {
                    let (resp, save_failed) = {
                        let _w = shared.trust_write_mu.lock().unwrap();
                        let mut next_store = shared.trust_store.read().unwrap().clone();
                        let r = {
                            let mut mgr = shared.pairing_mgr.lock().unwrap();
                            if shared.config.allow_vps_key_auto_enroll {
                                if let Some(relay_token) = shared.vps_enroll_relay_token.as_deref() {
                                    let vps_res = handle_vps_key_enroll(
                                        &shared.room_id,
                                        relay_token,
                                        &shared.host_identity,
                                        &req,
                                        current_unix_sec(),
                                        &mut next_store,
                                    );
                                    if !vps_res.accepted
                                        && vps_res.reject_reason.as_deref()
                                            == Some("invalid VPS key enrollment proof")
                                        && mgr.active_session().is_some()
                                    {
                                        mgr.handle_pair_request(
                                            &req,
                                            current_unix_ms(),
                                            current_unix_sec(),
                                            &mut next_store,
                                        )
                                    } else {
                                        vps_res
                                    }
                                } else if mgr.active_session().is_some() {
                                    mgr.handle_pair_request(
                                        &req,
                                        current_unix_ms(),
                                        current_unix_sec(),
                                        &mut next_store,
                                    )
                                } else {
                                    PairResponse {
                                        accepted: false,
                                        host_id_pub: shared.host_identity.public_bytes(),
                                        e_h_pub: [0u8; 32],
                                        nonce_h: [0u8; 32],
                                        proof_h: [0u8; 32],
                                        sig_h: [0u8; 64],
                                        reject_reason: Some(
                                            "VPS key auto-enrollment requires relay_token".into(),
                                        ),
                                    }
                                }
                            } else {
                                mgr.handle_pair_request(
                                    &req,
                                    current_unix_ms(),
                                    current_unix_sec(),
                                    &mut next_store,
                                )
                            }
                        };
                        let mut failed = false;
                        if r.accepted {
                            if shared.trust_repo.save_trust_store(&next_store).is_err() {
                                failed = true;
                            } else {
                                let paired_dev = next_store.get(&req.client_device_id).cloned();
                                *shared.trust_store.write().unwrap() = next_store;
                                if let Some(dev) = paired_dev {
                                    let _ = shared.event_tx.try_send(SessionEvent::DevicePaired(dev));
                                }
                            }
                        }
                        (r, failed)
                    };
                    if save_failed {
                        let _ = transport.close().await;
                        return;
                    }
                    if let Ok(resp_frame) = Frame::new(1, 0, FramePayload::PairResponse(resp)) {
                        if let Ok(wire) = encode_cleartext(&resp_frame) {
                            let send_ok = matches!(
                                tokio::time::timeout(
                                    shared.config.handshake_timeout,
                                    transport.send(Channel::Control, &wire),
                                )
                                .await,
                                Ok(Ok(_))
                            );
                            if !send_ok {
                                let _ = transport.close().await;
                                return;
                            }
                        }
                    }
                    // Continue pre-auth loop: client may immediately follow with AuthHello or disconnect.
                }
                FramePayload::AuthHello(hello) => {
                    let is_preview = hello.is_preview;
                    let capabilities = hello.capabilities.clone();
                    let client_id_pub = hello.client_id_pub;
                    let res = {
                        let store = shared.trust_store.read().unwrap();
                        match HostAuthHandshake::process_hello(
                            &shared.host_identity,
                            &shared.room_id,
                            &store,
                            &hello,
                        ) {
                            Ok((hs, chal)) => {
                                let dev_name = store
                                    .get(hs.client_device_id())
                                    .map(|d| d.device_name.clone())
                                    .unwrap_or_else(|| hs.client_device_id().to_owned());
                                Ok((hs, chal, dev_name))
                            }
                            Err(reject) => Err(reject),
                        }
                    };
                    let (hs, challenge, device_name) = match res {
                        Ok(v) => v,
                        Err(reject) => {
                            if let Ok(rej_frame) =
                                Frame::new(1, 0, FramePayload::AuthReject(reject))
                            {
                                if let Ok(wire) = encode_cleartext(&rej_frame) {
                                    let _ = tokio::time::timeout(
                                        shared.config.handshake_timeout,
                                        transport.send(Channel::Control, &wire),
                                    )
                                    .await;
                                }
                            }
                            let _ = transport.close().await;
                            return;
                        }
                    };

                    let chal_frame = match Frame::new(1, 0, FramePayload::AuthChallenge(challenge))
                    {
                        Ok(f) => f,
                        Err(_) => {
                            let _ = transport.close().await;
                            return;
                        }
                    };
                    let Ok(chal_wire) = encode_cleartext(&chal_frame) else {
                        let _ = transport.close().await;
                        return;
                    };
                    if !matches!(
                        tokio::time::timeout(
                            shared.config.handshake_timeout,
                            transport.send(Channel::Control, &chal_wire),
                        )
                        .await,
                        Ok(Ok(_))
                    ) {
                        let _ = transport.close().await;
                        return;
                    }

                    // Wait for AuthConfirm.
                    let confirm_frame = match recv_pre_auth_control(
                        transport.as_ref(),
                        shared.config.handshake_timeout,
                        &mut shutdown_rx,
                    )
                    .await
                    {
                        Ok(PreAuthRecv::Frame(f)) => f,
                        Ok(PreAuthRecv::PromotedPeerPaired) => continue 'pre_auth,
                        Err(_) => {
                            let _ = transport.close().await;
                            return;
                        }
                    };

                    let FramePayload::AuthConfirm(confirm) = confirm_frame.payload else {
                        let reject = AuthReject {
                            code: AuthRejectCode::ProtocolError,
                            reason: "expected AuthConfirm".into(),
                        };
                        if let Ok(f) = Frame::new(2, 0, FramePayload::AuthReject(reject)) {
                            if let Ok(w) = encode_cleartext(&f) {
                                let _ = tokio::time::timeout(
                                    shared.config.handshake_timeout,
                                    transport.send(Channel::Control, &w),
                                )
                                .await;
                            }
                        }
                        let _ = transport.close().await;
                        return;
                    };

                    let device_id = hs.client_device_id().to_owned();
                    let session_keys = match hs.process_confirm(&confirm) {
                        Ok(keys) => keys,
                        Err(reject) => {
                            if let Ok(f) = Frame::new(2, 0, FramePayload::AuthReject(reject)) {
                                if let Ok(w) = encode_cleartext(&f) {
                                    let _ = tokio::time::timeout(
                                        shared.config.handshake_timeout,
                                        transport.send(Channel::Control, &w),
                                    )
                                    .await;
                                }
                            }
                            let _ = transport.close().await;
                            return;
                        }
                    };

                    break 'pre_auth (
                        device_id,
                        client_id_pub,
                        device_name,
                        capabilities,
                        is_preview,
                        session_keys,
                    );
                }
                _ => {
                    let reject = AuthReject {
                        code: AuthRejectCode::ProtocolError,
                        reason: "unexpected pre-auth frame".into(),
                    };
                    if let Ok(f) = Frame::new(1, 0, FramePayload::AuthReject(reject)) {
                        if let Ok(w) = encode_cleartext(&f) {
                            let _ = tokio::time::timeout(
                                shared.config.handshake_timeout,
                                transport.send(Channel::Control, &w),
                            )
                            .await;
                        }
                    }
                    let _ = transport.close().await;
                    return;
                }
            }
        };

        let (device_id, client_id_pub, device_name, capabilities, is_preview, session_keys) =
            auth_result;
        let mut aead = AeadSession::new(session_keys, Direction::HostToClient);
        let active_is_preview = Arc::new(AtomicBool::new(is_preview));

        // Atomic revocation check + clear any previous active client under strict lock order
        // `trust_store -> active_client`. We intentionally keep `active_client` as `None` until
        // `SessionReplaced` is emitted, `open_media()` succeeds, and `router_task` is fenced so
        // stale pre-replacement `SendMedia` commands cannot be routed into the new client.
        // Non-preempting rule: a Preview session NEVER disconnects an active Interactive session.
        let session_uid = shared
            .next_session_uid
            .fetch_add(1, Ordering::Relaxed);
        let (session_cmd_tx, mut session_cmd_rx) = mpsc::channel(128);
        let (signal_tx, mut signal_rx) = mpsc::channel(4);

        let (revoke_err, busy_interactive, prev_client) = {
            let store = shared.trust_store.read().unwrap();
            match store.lookup_active(&device_id, &client_id_pub) {
                Err(code) => (Some(code), false, None),
                Ok(_) => {
                    let mut active = shared.active_client.lock().unwrap();
                    let mut pending_interactive = shared.pending_interactive_auths.lock().unwrap();
                    if is_preview
                        && (*pending_interactive > 0
                            || active
                                .as_ref()
                                .is_some_and(|c| !c.is_preview.load(Ordering::Acquire)))
                    {
                        (None, true, None)
                    } else {
                        if !is_preview {
                            *pending_interactive += 1;
                        }
                        shared.latest_auth_uid.store(session_uid, Ordering::Release);
                        (None, false, active.take())
                    }
                }
            }
        };

        struct PendingInteractiveGuard {
            shared: Arc<HostShared>,
            active: bool,
        }
        impl Drop for PendingInteractiveGuard {
            fn drop(&mut self) {
                if self.active {
                    let _ac = self.shared.active_client.lock().unwrap();
                    let mut p = self.shared.pending_interactive_auths.lock().unwrap();
                    *p = p.saturating_sub(1);
                }
            }
        }
        let mut _pending_interactive_guard = PendingInteractiveGuard {
            shared: Arc::clone(&shared),
            active: !is_preview && revoke_err.is_none() && !busy_interactive,
        };

        if busy_interactive {
            let reject = AuthReject {
                code: AuthRejectCode::RateLimited,
                reason: "host_busy_interactive".into(),
            };
            if let Ok(enc) =
                aead.build_and_encrypt(Channel::Control, FramePayload::AuthReject(reject))
            {
                let _ = tokio::time::timeout(
                    HOST_REVOKE_FLUSH_TIMEOUT,
                    transport.send(Channel::Control, &enc),
                )
                .await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = transport.close().await;
            return;
        }

        if let Some(code) = revoke_err {
            let reject = AuthReject {
                code,
                reason: "device is no longer active in trust store".into(),
            };
            if let Ok(enc) =
                aead.build_and_encrypt(Channel::Control, FramePayload::AuthReject(reject))
            {
                let _ = tokio::time::timeout(
                    HOST_REVOKE_FLUSH_TIMEOUT,
                    transport.send(Channel::Control, &enc),
                )
                .await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = transport.close().await;
            return;
        }

        let had_prev_client = prev_client.is_some();
        if let Some(old) = prev_client {
            let old_id = old.device_id.clone();
            let _ = old.signal_tx.try_send(ActiveControlSignal::Replace);
            send_critical_event(
                &shared.event_tx,
                SessionEvent::SessionReplaced {
                    old_device_id: old_id,
                    new_device_id: device_id.clone(),
                },
            )
            .await;
        }

        // Open Media channel for the newly authenticated session while `active_client` is `None`.
        if transport.open_media().await.is_err() {
            if had_prev_client && shared.latest_auth_uid.load(Ordering::Acquire) == session_uid {
                let _ = shared.state_tx.send(SessionState::Disconnected);
                send_critical_event(
                    &shared.event_tx,
                    SessionEvent::StateChanged(SessionState::Disconnected),
                )
                .await;
            }
            let _ = transport.close().await;
            return;
        }

        // Drain/reject any stale commands already queued in `router_task` before installing new client.
        let (fence_ack_tx, fence_ack_rx) = oneshot::channel();
        if shared.fence_tx.send(fence_ack_tx).await.is_ok() {
            let _ = fence_ack_rx.await;
        }

        let install_res = {
            let store = shared.trust_store.read().unwrap();
            match store.lookup_active(&device_id, &client_id_pub) {
                Err(code) => Err(Some(code)),
                Ok(_) => {
                    let mut active = shared.active_client.lock().unwrap();
                    if shared.latest_auth_uid.load(Ordering::Acquire) != session_uid {
                        Err(None)
                    } else {
                        *active = Some(ActiveHostClient {
                            session_uid,
                            device_id: device_id.clone(),
                            device_name: device_name.clone(),
                            is_preview: Arc::clone(&active_is_preview),
                            cmd_tx: session_cmd_tx,
                            signal_tx,
                        });
                        if _pending_interactive_guard.active {
                            let mut p = shared.pending_interactive_auths.lock().unwrap();
                            *p = p.saturating_sub(1);
                            _pending_interactive_guard.active = false;
                        }
                        Ok(())
                    }
                }
            }
        };

        match install_res {
            Ok(()) => {}
            Err(Some(code)) => {
                let reject = AuthReject {
                    code,
                    reason: "device is no longer active in trust store".into(),
                };
                if let Ok(enc) =
                    aead.build_and_encrypt(Channel::Control, FramePayload::AuthReject(reject))
                {
                    let _ = tokio::time::timeout(
                        HOST_REVOKE_FLUSH_TIMEOUT,
                        transport.send(Channel::Control, &enc),
                    )
                    .await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = transport.close().await;
                return;
            }
            Err(None) => {
                let _ = transport.close().await;
                return;
            }
        }

        let kind = transport.kind();
        sync_stats_direct_fields(&shared.stats, transport.as_ref(), kind);
        let _ = shared
            .state_tx
            .send(SessionState::Connected { transport: kind });
        send_critical_event(
            &shared.event_tx,
            SessionEvent::StateChanged(SessionState::Connected { transport: kind }),
        )
        .await;
        send_critical_event(
            &shared.event_tx,
            SessionEvent::PeerAuthenticated {
                device_id: device_id.clone(),
                device_name,
                capabilities,
                is_preview,
            },
        )
        .await;

        let mut initial_lan_cands: Option<LanCandidates> = None;
        let mut stun_cands: Option<(
            oneshot::Receiver<Option<LanCandidates>>,
            tokio::task::JoinHandle<()>,
        )> = None;
        if shared.p2p_enabled.load(Ordering::Acquire)
            && shared.config.transport_mode != TransportMode::ForceWss
        {
            initial_lan_cands = transport.local_lan_candidates();
            stun_cands = Some(P2pRefreshState::spawn_discovery_task(&transport));
        }

        let exit = run_active_host_loop(
            &shared,
            session_uid,
            Arc::clone(&active_is_preview),
            Arc::clone(&transport),
            &mut aead,
            &mut session_cmd_rx,
            &mut signal_rx,
            &mut shutdown_rx,
            initial_lan_cands,
            stun_cands,
        )
        .await;

        // Clear active slot only if it still points to this session_uid.
        let cleared = {
            let mut active = shared.active_client.lock().unwrap();
            if active.as_ref().is_some_and(|a| a.session_uid == session_uid) {
                *active = None;
                true
            } else {
                false
            }
        };
        if cleared {
            clear_stats_transport(&shared.stats);
            let _ = shared.state_tx.send(SessionState::Disconnected);
            send_critical_event(
                &shared.event_tx,
                SessionEvent::StateChanged(SessionState::Disconnected),
            )
            .await;
        }

        if exit == HostLoopExit::PeerDisconnectedOnControl && !*shutdown_rx.borrow() && cleared {
            // Only detach Media while keeping Control open when we may promote a pending client
            // onto this standby Host Control socket. Otherwise `transport.close()` closes Control
            // before Media so replacement sessions cannot collide on `conn_id == 0`.
            let _ = transport.close_media().await;
            if wait_for_promoted_peer_paired(
                transport.as_ref(),
                shared.config.handshake_timeout.min(Duration::from_millis(500)),
                &mut shutdown_rx,
            )
            .await
            .is_ok()
            {
                continue 'session_loop;
            }
        }
        break 'session_loop;
    }

    let _ = transport.close().await;
}

const HOST_CTRL_URGENT_QUEUE_CAP: usize = 128;
const HOST_CTRL_BULK_QUEUE_CAP: usize = 32;
const HOST_CTRL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
const HOST_REVOKE_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

#[allow(clippy::too_many_arguments)]
async fn run_active_host_loop(
    shared: &Arc<HostShared>,
    _session_uid: u64,
    active_is_preview: Arc<AtomicBool>,
    transport: Arc<dyn Transport>,
    aead: &mut AeadSession,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    signal_rx: &mut mpsc::Receiver<ActiveControlSignal>,
    shutdown_rx: &mut watch::Receiver<bool>,
    initial_lan_cands: Option<LanCandidates>,
    stun_cands: Option<(
        oneshot::Receiver<Option<LanCandidates>>,
        tokio::task::JoinHandle<()>,
    )>,
) -> HostLoopExit {
    let mut tracker = HeartbeatTracker::new(
        shared.config.heartbeat_interval,
        shared.config.heartbeat_timeout,
        Instant::now(),
    );
    let tick_period = (shared.config.heartbeat_interval / 2)
        .max(Duration::from_millis(50))
        .min(Duration::from_millis(500));
    let mut hb_ticker = tokio::time::interval(tick_period);
    hb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut last_kind = transport.kind();
    let mut sent_first_idr = false;
    let mut ctrl_fallback_replay_floor: Option<(u64, Instant)> = None;

    let lan_notify = Arc::new(Notify::new());
    let mut lan_upgrader = LanUpgradeCoordinator::new();
    let mut p2p_state = P2pRefreshState::new(
        shared.p2p_enabled.load(Ordering::Acquire),
        initial_lan_cands.clone(),
        stun_cands,
    );
    let relay_keepalive_task = spawn_lan_relay_keepalive_task(Arc::clone(&transport));

    type CtrlItem = (
        FramePayload,
        Option<oneshot::Sender<Result<SendMetrics, ClientError>>>,
    );
    let (ctrl_urgent_tx, mut ctrl_urgent_rx) = mpsc::channel::<CtrlItem>(HOST_CTRL_URGENT_QUEUE_CAP);
    let (ctrl_bulk_tx, mut ctrl_bulk_rx) = mpsc::channel::<CtrlItem>(HOST_CTRL_BULK_QUEUE_CAP);
    let (ctrl_revoke_tx, mut ctrl_revoke_rx) =
        oneshot::channel::<(AuthReject, oneshot::Sender<()>)>();
    let mut ctrl_revoke_tx = Some(ctrl_revoke_tx);
    let (ctrl_fatal_tx, mut ctrl_fatal_rx) = mpsc::channel::<ClientError>(2);
    let (ctrl_stop_tx, mut ctrl_stop_rx) = watch::channel(false);
    let mut ctrl_cipher = aead.take_control_sender();
    let ctrl_transport = Arc::clone(&transport);
    let ctrl_stats = Arc::clone(&shared.stats);
    let ctrl_lan_notify = Arc::clone(&lan_notify);
    let mut ctrl_last_kind = last_kind;
    let ctrl_writer_task = tokio::spawn(async move {
        let mut revoke_pending = true;
        loop {
            if *ctrl_stop_rx.borrow() {
                break;
            }
            let next_revoke = if revoke_pending {
                match ctrl_revoke_rx.try_recv() {
                    Ok(v) => {
                        revoke_pending = false;
                        Some(v)
                    }
                    Err(oneshot::error::TryRecvError::Closed) => {
                        revoke_pending = false;
                        None
                    }
                    Err(oneshot::error::TryRecvError::Empty) => None,
                }
            } else {
                None
            };
            if let Some((reject, done_tx)) = next_revoke {
                if let Ok(enc) = ctrl_cipher.build_and_encrypt(FramePayload::AuthReject(reject)) {
                    let _ = tokio::time::timeout(
                        HOST_REVOKE_FLUSH_TIMEOUT,
                        ctrl_transport.send(Channel::Control, &enc),
                    )
                    .await;
                }
                let _ = done_tx.send(());
                break;
            }

            let next_item: Option<CtrlItem> = if let Ok(v) = ctrl_urgent_rx.try_recv() {
                Some(v)
            } else if let Ok(v) = ctrl_bulk_rx.try_recv() {
                Some(v)
            } else {
                tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut ctrl_stop_rx) => None,
                    rev = &mut ctrl_revoke_rx, if revoke_pending => {
                        revoke_pending = false;
                        if let Ok((reject, done_tx)) = rev {
                            if let Ok(enc) = ctrl_cipher.build_and_encrypt(FramePayload::AuthReject(reject)) {
                                let _ = tokio::time::timeout(
                                    HOST_REVOKE_FLUSH_TIMEOUT,
                                    ctrl_transport.send(Channel::Control, &enc),
                                )
                                .await;
                            }
                            let _ = done_tx.send(());
                            break;
                        }
                        continue;
                    }
                    item = ctrl_urgent_rx.recv() => item,
                    item = ctrl_bulk_rx.recv() => item,
                }
            };
            let Some((payload, reply)) = next_item else {
                break;
            };
            let enc = match ctrl_cipher.build_and_encrypt(payload) {
                Ok(e) => e,
                Err(e) if matches!(e, ClientError::Proto(core_proto::ProtoError::NonceOverflow)) => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Proto(core_proto::ProtoError::NonceOverflow)));
                    }
                    let _ = ctrl_fatal_tx.try_send(e);
                    break;
                }
                Err(e) => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(e));
                    }
                    continue;
                }
            };
            let send_outcome = tokio::select! {
                biased;
                _ = wait_watch_true(&mut ctrl_stop_rx) => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Closed));
                    }
                    break;
                }
                rev = &mut ctrl_revoke_rx, if revoke_pending => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Closed));
                    }
                    if let Ok((reject, done_tx)) = rev {
                        if let Ok(enc_rev) = ctrl_cipher.build_and_encrypt(FramePayload::AuthReject(reject)) {
                            let _ = tokio::time::timeout(
                                HOST_REVOKE_FLUSH_TIMEOUT,
                                ctrl_transport.send(Channel::Control, &enc_rev),
                            )
                            .await;
                        }
                        let _ = done_tx.send(());
                    }
                    break;
                }
                r = tokio::time::timeout(
                    HOST_CTRL_WRITE_TIMEOUT,
                    ctrl_transport.send(Channel::Control, &enc),
                ) => r,
            };
            let cur_kind = ctrl_transport.kind();
            if cur_kind != ctrl_last_kind {
                ctrl_last_kind = cur_kind;
                ctrl_lan_notify.notify_one();
            }
            match send_outcome {
                Ok(Ok(metrics)) => {
                    {
                        let mut s = ctrl_stats.write().unwrap();
                        s.tx_bytes = s.tx_bytes.saturating_add(enc.len() as u64);
                        s.tx_control_frames = s.tx_control_frames.saturating_add(1);
                    }
                    if let Some(r) = reply {
                        let _ = r.send(Ok(metrics));
                    }
                }
                Ok(Err(e)) => {
                    let ce = ClientError::from(e);
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Transport(ce.to_string())));
                    }
                    let _ = ctrl_fatal_tx.try_send(ce);
                    break;
                }
                Err(_) => {
                    let ce = ClientError::Transport("host control send timed out".into());
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Transport(ce.to_string())));
                    }
                    let _ = ctrl_fatal_tx.try_send(ce);
                    break;
                }
            }
        }
    });

    let queue_ctrl = |payload: FramePayload,
                      reply: Option<oneshot::Sender<Result<SendMetrics, ClientError>>>| {
        match payload {
            FramePayload::ClipboardSync(_) => {
                if let Err(err) = ctrl_bulk_tx.try_send((payload, reply)) {
                    let maybe_r = match err {
                        mpsc::error::TrySendError::Full((_, r)) => {
                            r.map(|tx| (tx, ClientError::Transport("host clipboard send queue full".into())))
                        }
                        mpsc::error::TrySendError::Closed((_, r)) => {
                            r.map(|tx| (tx, ClientError::Closed))
                        }
                    };
                    if let Some((tx, ce)) = maybe_r {
                        let _ = tx.send(Err(ce));
                    }
                }
            }
            other => {
                if let Err(err) = ctrl_urgent_tx.try_send((other, reply)) {
                    let maybe_r = match err {
                        mpsc::error::TrySendError::Full((_, r)) => {
                            r.map(|tx| (tx, ClientError::Transport("host control send queue full".into())))
                        }
                        mpsc::error::TrySendError::Closed((_, r)) => {
                            r.map(|tx| (tx, ClientError::Closed))
                        }
                    };
                    if let Some((tx, ce)) = maybe_r {
                        let _ = tx.send(Err(ce));
                    }
                }
            }
        }
    };

    if let Some(cands) = initial_lan_cands.clone() {
        queue_ctrl(FramePayload::LanCandidates(cands), None);
    }

    // Probe RTT immediately at t = 0 under normal heartbeat intervals (respecting deferred intervals).
    if shared.config.heartbeat_interval <= Duration::from_secs(10) {
        queue_ctrl(
            FramePayload::PingPong(tracker.take_initial_ping(Instant::now())),
            None,
        );
    }

    const MEDIA_TX_QUEUE_CAP: usize = 16;
    let (media_tx, mut media_rx) =
        mpsc::channel::<(FramePayload, oneshot::Sender<Result<SendMetrics, ClientError>>)>(
            MEDIA_TX_QUEUE_CAP,
        );
    let (media_fatal_tx, mut media_fatal_rx) = mpsc::channel::<bool>(2);
    let (media_stop_tx, mut media_stop_rx) = watch::channel(false);
    let mut media_cipher = aead.take_media_sender();
    let media_transport = Arc::clone(&transport);
    let media_stats = Arc::clone(&shared.stats);
    let media_lan_notify = Arc::clone(&lan_notify);
    let mut media_last_kind = last_kind;
    let media_writer_task = tokio::spawn(async move {
        let mut force_reliable_next_idr = false;
        loop {
            let item = tokio::select! {
                biased;
                _ = wait_watch_true(&mut media_stop_rx) => break,
                item = media_rx.recv() => match item {
                    Some(v) => v,
                    None => break,
                }
            };
            let (payload, reply) = item;
            let is_video = matches!(payload, FramePayload::VideoFrame(_));
            let (use_unreliable, high_redundancy) = match &payload {
                FramePayload::VideoConfig(_) => {
                    force_reliable_next_idr = true;
                    (false, false)
                }
                FramePayload::AudioConfig(_) => (false, false),
                FramePayload::VideoFrame(vf) => {
                    if vf.is_idr && force_reliable_next_idr {
                        force_reliable_next_idr = false;
                        (false, false)
                    } else {
                        (true, vf.is_idr)
                    }
                }
                FramePayload::AudioFrame(_) => (true, true),
                _ => (false, false),
            };
            let (wire_seq, enc) = match media_cipher.build_and_encrypt(payload) {
                Ok(e) => e,
                Err(e) if matches!(e, ClientError::Proto(core_proto::ProtoError::NonceOverflow)) => {
                    let _ = reply.send(Err(e));
                    let _ = media_fatal_tx.try_send(false);
                    break;
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                    continue;
                }
            };
            let send_res = tokio::select! {
                biased;
                _ = wait_watch_true(&mut media_stop_rx) => {
                    let _ = reply.send(Err(ClientError::Closed));
                    break;
                }
                r = async {
                    if use_unreliable {
                        media_transport
                            .send_media_unreliable(&enc, high_redundancy)
                            .await
                    } else {
                        media_transport.send(Channel::Media, &enc).await
                    }
                } => r,
            };
            let cur_kind = media_transport.kind();
            if cur_kind != media_last_kind {
                media_last_kind = cur_kind;
                media_lan_notify.notify_one();
            }
            match send_res {
                Ok(metrics) => {
                    {
                        let mut s = media_stats.write().unwrap();
                        s.tx_bytes = s.tx_bytes.saturating_add(enc.len() as u64);
                        s.last_media_send_stall_ms = metrics.send_stall_ms;
                        if is_video {
                            s.tx_video_frames = s.tx_video_frames.saturating_add(1);
                            s.last_sent_video_seq = wire_seq;
                        }
                    }
                    let _ = reply.send(Ok(metrics));
                }
                Err(e) => {
                    let ce = ClientError::from(e);
                    let media_transport_err = matches!(
                        ce,
                        ClientError::Closed
                            | ClientError::Transport(_)
                            | ClientError::PeerDisconnected(_)
                    );
                    let _ = reply.send(Err(ce));
                    let _ = media_fatal_tx.try_send(media_transport_err);
                    break;
                }
            }
        }
    });

    let p2p_retry_timer = tokio::time::sleep_until(Instant::now() + Duration::from_secs(3600));
    tokio::pin!(p2p_retry_timer);
    let mut armed_p2p_retry_deadline: Option<Instant> = None;

    let exit = loop {
        let next_p2p_deadline = p2p_state.retry_at;
        if next_p2p_deadline != armed_p2p_retry_deadline {
            armed_p2p_retry_deadline = next_p2p_deadline;
            if let Some(d) = next_p2p_deadline {
                p2p_retry_timer.as_mut().reset(d);
            }
        }
        tokio::select! {
            biased;

            sig = signal_rx.recv() => {
                match sig {
                    Some(ActiveControlSignal::Revoke(reject)) => {
                        if let Some(revoke_tx) = ctrl_revoke_tx.take() {
                            let (done_tx, done_rx) = oneshot::channel();
                            if revoke_tx.send((reject, done_tx)).is_ok() {
                                let _ = tokio::time::timeout(
                                    HOST_REVOKE_FLUSH_TIMEOUT,
                                    done_rx,
                                )
                                .await;
                            }
                        }
                        break HostLoopExit::Other;
                    }
                    Some(ActiveControlSignal::Replace)
                    | Some(ActiveControlSignal::Shutdown)
                    | None => break HostLoopExit::Other,
                }
            }

            _ = wait_watch_true(shutdown_rx) => {
                break HostLoopExit::Other;
            }

            _ = lan_notify.notified() => {
                sync_host_transport_kind(
                    shared,
                    transport.as_ref(),
                    &mut last_kind,
                    aead,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await;
            }

            _ = transport.wait_kind_change(last_kind) => {
                sync_host_transport_kind(
                    shared,
                    transport.as_ref(),
                    &mut last_kind,
                    aead,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await;
            }

            stun_res = async {
                if let Some(rx) = p2p_state.discovery_rx.as_mut() {
                    rx.await
                } else {
                    std::future::pending().await
                }
            }, if p2p_state.discovery_rx.is_some() => {
                p2p_state.clear_discovery();
                if let Ok(Some(cands)) = stun_res {
                    if let Some(to_send) = p2p_state.on_discovery_finished(cands) {
                        if !is_lan_direct_kind(transport.kind()) && p2p_state.enabled {
                            queue_ctrl(FramePayload::LanCandidates(to_send), None);
                        }
                    }
                }
            }

            _ = &mut p2p_retry_timer, if armed_p2p_retry_deadline.is_some() => {
                armed_p2p_retry_deadline = None;
                p2p_state.retry_at = None;
                if p2p_state.enabled && !is_lan_direct_kind(transport.kind()) {
                    p2p_state.schedule_fallback_retry(Instant::now());
                    handle_p2p_refresh_candidates(
                        shared.config.transport_mode != TransportMode::ForceWss,
                        &mut p2p_state,
                        &mut lan_upgrader,
                        &transport,
                        &shared.stats,
                        &lan_notify,
                        live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                    );
                }
            }

            maybe_ctrl_err = ctrl_fatal_rx.recv() => {
                let _ = maybe_ctrl_err;
                break HostLoopExit::Other;
            }

            maybe_media_err = media_fatal_rx.recv() => {
                match maybe_media_err {
                    Some(true) => {
                        break drain_control_for_peer_disconnect(
                            transport.as_ref(),
                            CONTROL_PROMOTION_DRAIN_TIMEOUT,
                            signal_rx,
                            shutdown_rx,
                        )
                        .await;
                    }
                    Some(false) | None => break HostLoopExit::Other,
                }
            }

            ctrl_res = transport.recv(Channel::Control) => {
                let Ok(msg) = ctrl_res else { break HostLoopExit::Other; };
                sync_host_transport_kind(
                    shared,
                    transport.as_ref(),
                    &mut last_kind,
                    aead,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await;
                let bytes = match extract_wire_record(msg) {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(ClientError::PeerDisconnected(_)) => {
                        break HostLoopExit::PeerDisconnectedOnControl;
                    }
                    Err(_) => break HostLoopExit::Other,
                };
                let now = Instant::now();
                let wire_nonce = extract_aead_nonce(&bytes);
                let frame = match aead.decrypt_and_validate(Channel::Control, &bytes) {
                    Ok(f) => {
                        if let Some((floor, deadline)) = ctrl_fallback_replay_floor {
                            if now <= deadline {
                                if wire_nonce.is_some_and(|n| n <= floor) {
                                    tracing::debug!(
                                        nonce = ?wire_nonce,
                                        floor,
                                        "discarded stale pre-upgrade relay control packet on host after LAN fallback"
                                    );
                                    continue;
                                }
                            } else {
                                ctrl_fallback_replay_floor = None;
                            }
                        }
                        tracker.on_rx_any(now);
                        {
                            let mut s = shared.stats.write().unwrap();
                            s.rx_bytes = s.rx_bytes.saturating_add(bytes.len() as u64);
                            s.rx_control_frames = s.rx_control_frames.saturating_add(1);
                        }
                        f
                    }
                    Err(ClientError::Proto(core_proto::ProtoError::ReplayNonce { nonce, .. }))
                        if ctrl_fallback_replay_floor
                            .is_some_and(|(floor, deadline)| nonce <= floor && now <= deadline) =>
                    {
                        tracing::debug!(
                            nonce,
                            "discarded stale pre-upgrade relay control packet on host after LAN fallback"
                        );
                        continue;
                    }
                    Err(ClientError::Proto(core_proto::ProtoError::InvalidFrameType(ft))) => {
                        tracing::warn!(
                            frame_type = ft,
                            "ignoring unknown post-auth Mode B control frame type"
                        );
                        continue;
                    }
                    Err(e) => {
                        let _ = shared.event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Control,
                            error: e.to_string(),
                        });
                        break HostLoopExit::Other;
                    }
                };
                if !dispatch_host_control_frame(
                    frame,
                    &transport,
                    &queue_ctrl,
                    &mut tracker,
                    now,
                    shared,
                    &active_is_preview,
                    &mut lan_upgrader,
                    &lan_notify,
                    &mut p2p_state,
                )
                .await
                {
                    break HostLoopExit::Other;
                }
                sync_host_transport_kind(
                    shared,
                    transport.as_ref(),
                    &mut last_kind,
                    aead,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await;
            }

            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break HostLoopExit::Other; };
                match cmd {
                    SessionCommand::Disconnect => break HostLoopExit::Other,
                    SessionCommand::SwitchTransportMode(_) => {}
                    SessionCommand::SetP2pEnabled(enabled) => {
                        shared.p2p_enabled.store(enabled, Ordering::Release);
                        handle_p2p_set_enabled(
                            enabled,
                            shared.config.transport_mode != TransportMode::ForceWss,
                            &mut p2p_state,
                            &mut lan_upgrader,
                            &transport,
                            &shared.stats,
                            &lan_notify,
                            live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                            &queue_ctrl,
                        )
                        .await;
                        sync_host_transport_kind(
                            shared,
                            transport.as_ref(),
                            &mut last_kind,
                            aead,
                            &mut ctrl_fallback_replay_floor,
                            &mut p2p_state,
                        )
                        .await;
                    }
                    SessionCommand::RefreshP2pCandidates => {
                        handle_p2p_refresh_candidates(
                            shared.config.transport_mode != TransportMode::ForceWss,
                            &mut p2p_state,
                            &mut lan_upgrader,
                            &transport,
                            &shared.stats,
                            &lan_notify,
                            live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                        );
                    }
                    SessionCommand::SendControl { payload, reply } => {
                        queue_ctrl(payload, Some(reply));
                    }
                    SessionCommand::SendMedia { payload, reply } => {
                        let (is_idr, reject_pre_idr_pframe) = match &payload {
                            FramePayload::VideoFrame(vf) => (vf.is_idr, !vf.is_idr && !sent_first_idr),
                            _ => (false, false),
                        };
                        if reject_pre_idr_pframe {
                            let _ = reply.send(Err(ClientError::NotConnected));
                            continue;
                        }
                        match media_tx.try_send((payload, reply)) {
                            Ok(()) => {
                                if is_idr {
                                    sent_first_idr = true;
                                }
                            }
                            Err(err) => match err {
                                mpsc::error::TrySendError::Full((_, r)) => {
                                    let _ = r.send(Err(ClientError::Transport(
                                        "media send queue full (backpressure)".into(),
                                    )));
                                }
                                mpsc::error::TrySendError::Closed((_, r)) => {
                                    let _ = r.send(Err(ClientError::Closed));
                                }
                            },
                        }
                    }
                }
            }

            media_res = transport.recv(Channel::Media) => {
                sync_host_transport_kind(
                    shared,
                    transport.as_ref(),
                    &mut last_kind,
                    aead,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await;
                let msg = match media_res {
                    Ok(m) => m,
                    Err(_) => {
                        break drain_control_for_peer_disconnect(
                            transport.as_ref(),
                            CONTROL_PROMOTION_DRAIN_TIMEOUT,
                            signal_rx,
                            shutdown_rx,
                        )
                        .await;
                    }
                };
                let bytes = match extract_media_wire_record(msg) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = shared.event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Media,
                            error: e.to_string(),
                        });
                        break HostLoopExit::Other;
                    }
                };
                let frame = match aead.decrypt_and_validate(Channel::Media, &bytes) {
                    Ok(f) => f,
                    Err(ClientError::Proto(core_proto::ProtoError::ReplayNonce { nonce, last })) => {
                        tracing::debug!(
                            nonce,
                            last,
                            "discarded stale/duplicate out-of-window media record on host"
                        );
                        continue;
                    }
                    Err(e) => {
                        let _ = shared.event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Media,
                            error: e.to_string(),
                        });
                        break HostLoopExit::Other;
                    }
                };
                // Host generally does not expect incoming Media frames in v1, but if any valid
                // Media frame arrives after expected_channel() == Some(Media) passes, ignore/accept safely.
                let _ = frame;
            }

            _ = hb_ticker.tick() => {
                sync_host_transport_kind(
                    shared,
                    transport.as_ref(),
                    &mut last_kind,
                    aead,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await;
                let now = Instant::now();
                if tracker.is_timed_out(now).is_some() {
                    break HostLoopExit::Other;
                }
                if let Some(ping) = tracker.next_ping_if_due(now) {
                    queue_ctrl(FramePayload::PingPong(ping), None);
                }
            }
        }
    };

    stop_writer_task(&ctrl_stop_tx, ctrl_writer_task).await;
    stop_writer_task(&media_stop_tx, media_writer_task).await;
    relay_keepalive_task.abort();
    lan_upgrader.abort();
    exit
}

async fn sync_host_transport_kind(
    shared: &Arc<HostShared>,
    transport: &dyn Transport,
    last_kind: &mut TransportKind,
    aead: &AeadSession,
    ctrl_fallback_replay_floor: &mut Option<(u64, Instant)>,
    p2p_state: &mut P2pRefreshState,
) {
    let current_kind = transport.kind();
    let current_path = transport.direct_path_kind();
    let current_ctrl = transport.direct_control_active();
    if current_kind != *last_kind {
        let prev_kind = *last_kind;
        *last_kind = current_kind;
        if is_lan_direct_kind(prev_kind) && !is_lan_direct_kind(current_kind) {
            if let Some(floor) = aead.control_last_seen_nonce() {
                *ctrl_fallback_replay_floor = Some((floor, Instant::now() + LAN_FALLBACK_REPLAY_GRACE));
            }
            p2p_state.schedule_fallback_retry(Instant::now());
        } else if is_lan_direct_kind(current_kind) {
            *ctrl_fallback_replay_floor = None;
            p2p_state.on_direct_connected();
        }
        sync_stats_direct_fields(&shared.stats, transport, current_kind);
        let _ = shared
            .state_tx
            .send(SessionState::Connected {
                transport: current_kind,
            });
        send_critical_event(
            &shared.event_tx,
            SessionEvent::StateChanged(SessionState::Connected {
                transport: current_kind,
            }),
        )
        .await;
    } else {
        let mut s = shared.stats.write().unwrap();
        if s.direct_path != current_path || s.direct_control_active != current_ctrl {
            s.direct_path = current_path;
            s.direct_control_active = current_ctrl;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_host_control_frame<F>(
    frame: Frame,
    transport: &Arc<dyn Transport>,
    queue_ctrl: &F,
    tracker: &mut HeartbeatTracker,
    now: Instant,
    shared: &Arc<HostShared>,
    active_is_preview: &Arc<AtomicBool>,
    lan_upgrader: &mut LanUpgradeCoordinator,
    lan_notify: &Arc<Notify>,
    p2p_state: &mut P2pRefreshState,
) -> bool
where
    F: Fn(FramePayload, Option<oneshot::Sender<Result<SendMetrics, ClientError>>>),
{
    match frame.payload {
        FramePayload::PingPong(pp) => {
            if !pp.is_pong {
                let pong = tracker.on_rx_ping(pp, now);
                queue_ctrl(FramePayload::PingPong(pong), None);
            } else if let Some(rtt_ms) = tracker.on_rx_pong(pp, now) {
                let snap = {
                    let mut s = shared.stats.write().unwrap();
                    s.last_rtt_ms = rtt_ms;
                    s.ewma_rtt_ms = tracker.ewma_rtt_ms();
                    s.min_rtt_ms = tracker.min_rtt_ms();
                    s.active_transport = Some(transport.kind());
                    s.direct_path = transport.direct_path_kind();
                    s.direct_control_active = transport.direct_control_active();
                    s.clone()
                };
                let _ = shared.event_tx.try_send(SessionEvent::StatsUpdated(snap));
            }
        }
        FramePayload::MediaAck(ack) => {
            {
                let mut s = shared.stats.write().unwrap();
                s.last_decoded_video_seq = ack.last_decoded_seq;
                s.client_decode_ms = ack.decode_ms;
                s.client_recv_queue_depth = ack.recv_queue_depth;
            }
            let _ = shared.event_tx.try_send(SessionEvent::MediaAck(ack));
        }
        FramePayload::RequestIdr(req) => {
            if req.reason == core_proto::IdrReason::PacketLoss {
                transport.notify_media_packet_loss();
            }
            send_critical_event(
                &shared.event_tx,
                SessionEvent::IdrRequested { reason: req.reason },
            )
            .await;
        }
        FramePayload::MouseMoveRel(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::MouseMoveRel(ev)));
            }
        }
        FramePayload::MouseMoveAbs(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::MouseMoveAbs(ev)));
            }
        }
        FramePayload::MouseButton(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::MouseButton(ev)));
            }
        }
        FramePayload::MouseWheel(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::MouseWheel(ev)));
            }
        }
        FramePayload::TouchEvent(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::TouchEvent(ev)));
            }
        }
        FramePayload::KeyEvent(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::KeyEvent(ev)));
            }
        }
        FramePayload::UnicodeText(ev) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared
                    .event_tx
                    .try_send(SessionEvent::Input(InputEvent::UnicodeText(ev)));
            }
        }
        FramePayload::ClipboardSync(cb) => {
            if !active_is_preview.load(Ordering::Acquire) {
                let _ = shared.event_tx.try_send(SessionEvent::Clipboard(cb));
            }
        }
        FramePayload::DisplayConfig(dc) => {
            send_critical_event(&shared.event_tx, SessionEvent::DisplayConfig(dc)).await;
        }
        FramePayload::QualityConfig(qc) => {
            send_critical_event(&shared.event_tx, SessionEvent::QualityConfig(qc)).await;
        }
        FramePayload::SessionModeConfig(cfg) => {
            active_is_preview.store(cfg.mode == core_proto::SessionMode::Preview, Ordering::Release);
            send_critical_event(&shared.event_tx, SessionEvent::SessionModeChanged(cfg)).await;
        }
        FramePayload::SwitchMonitor(sm) => {
            send_critical_event(&shared.event_tx, SessionEvent::SwitchMonitor(sm)).await;
        }
        FramePayload::RequestMonitors(_) => {
            send_critical_event(&shared.event_tx, SessionEvent::MonitorsRequested).await;
        }
        FramePayload::SystemAction(action) => {
            if !active_is_preview.load(Ordering::Acquire)
                || matches!(action, core_proto::SystemAction::QueryLockState)
            {
                send_critical_event(&shared.event_tx, SessionEvent::SystemAction(action)).await;
            }
        }
        FramePayload::LanCandidates(cands) => {
            p2p_state.last_peer_cands = Some(cands.clone());
            if p2p_state.enabled
                && shared.config.transport_mode != TransportMode::ForceWss
                && !is_lan_direct_kind(transport.kind())
            {
                lan_upgrader.submit(
                    cands,
                    live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                    transport,
                    &shared.stats,
                    lan_notify,
                );
            }
        }
        _ => {
            let _ = shared.event_tx.try_send(SessionEvent::ProtocolViolation {
                channel: Channel::Control,
                error: format!(
                    "unexpected frame {:?} on host control channel",
                    frame.header.frame_type
                ),
            });
            return false;
        }
    }
    true
}
