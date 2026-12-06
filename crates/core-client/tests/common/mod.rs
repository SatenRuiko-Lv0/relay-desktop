use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::{mpsc, Mutex as AsyncMutex};

use core_proto::{Channel, RelayReply, RelayStatus, Role};
use core_transport::{
    LanTransport, SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
    TransportConnector, TransportError, TransportKind, TransportMessage,
};

use core_client::error::ClientError;
use core_client::host_session::HostTransportAcceptor;

#[derive(Debug, Clone)]
pub struct ObservedWirePacket {
    pub from_role: Role,
    pub channel: Channel,
    pub bytes: Vec<u8>,
}

struct PeerPairEndpoints {
    host_ctrl_tx: mpsc::Sender<TransportMessage>,
    client_ctrl_tx: mpsc::Sender<TransportMessage>,
    host_media_tx: Option<mpsc::Sender<TransportMessage>>,
    client_media_tx: Option<mpsc::Sender<TransportMessage>>,
}

struct SwitchboardInner {
    pairs: HashMap<u64, PeerPairEndpoints>,
    host_accept_tx: Option<mpsc::Sender<Box<dyn Transport>>>,
    observed: Vec<ObservedWirePacket>,
    link_severed: bool,
    injected_media_stall_ms: u64,
}

/// In-memory dual-channel relay switchboard for deterministic `core-client` integration tests.
pub struct MockSwitchboard {
    inner: Mutex<SwitchboardInner>,
    host_accept_rx: AsyncMutex<mpsc::Receiver<Box<dyn Transport>>>,
    connect_calls: AtomicU64,
}

impl MockSwitchboard {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::channel(64);
        Arc::new(Self {
            inner: Mutex::new(SwitchboardInner {
                pairs: HashMap::new(),
                host_accept_tx: Some(tx),
                observed: Vec::new(),
                link_severed: false,
                injected_media_stall_ms: 0,
            }),
            host_accept_rx: AsyncMutex::new(rx),
            connect_calls: AtomicU64::new(0),
        })
    }

    pub fn set_link_severed(&self, severed: bool) {
        let to_notify: Vec<mpsc::Sender<TransportMessage>> = {
            let mut inner = self.inner.lock().unwrap();
            inner.link_severed = severed;
            if severed {
                let mut senders = Vec::new();
                for p in inner.pairs.values() {
                    senders.push(p.host_ctrl_tx.clone());
                    senders.push(p.client_ctrl_tx.clone());
                }
                inner.pairs.clear();
                senders
            } else {
                Vec::new()
            }
        };
        for tx in to_notify {
            let _ = tx.try_send(TransportMessage::RelayNotice(RelayReply {
                status: RelayStatus::PeerDisconnected,
                reason: "simulated 3s link cut".into(),
            }));
        }
    }

    pub fn set_injected_media_stall_ms(&self, ms: u64) {
        self.inner.lock().unwrap().injected_media_stall_ms = ms;
    }

    pub fn connect_calls(&self) -> u64 {
        self.connect_calls.load(Ordering::Relaxed)
    }

    pub fn observed_records(&self) -> Vec<ObservedWirePacket> {
        self.inner.lock().unwrap().observed.clone()
    }

    pub fn clear_observed(&self) {
        self.inner.lock().unwrap().observed.clear();
    }

    /// Injects raw bytes directly toward `target_role` on `(conn_id, channel)`.
    pub fn inject_raw_to(&self, conn_id: u64, target_role: Role, channel: Channel, bytes: Vec<u8>) {
        let tx = {
            let inner = self.inner.lock().unwrap();
            let Some(pair) = inner.pairs.get(&conn_id) else {
                return;
            };
            match (target_role, channel) {
                (Role::Host, Channel::Control) => Some(pair.host_ctrl_tx.clone()),
                (Role::Client, Channel::Control) => Some(pair.client_ctrl_tx.clone()),
                (Role::Host, Channel::Media) => pair.host_media_tx.clone(),
                (Role::Client, Channel::Media) => pair.client_media_tx.clone(),
            }
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(TransportMessage::WireRecord(Bytes::from(bytes)));
        }
    }

    pub fn active_conn_ids(&self) -> Vec<u64> {
        self.inner.lock().unwrap().pairs.keys().copied().collect()
    }

    /// Spawns a client-side `TransportConnector` connected to this switchboard.
    pub fn client_connector(self: &Arc<Self>, expected_token: impl Into<String>) -> Arc<MockConnector> {
        Arc::new(MockConnector {
            sb: Arc::clone(self),
            expected_token: expected_token.into(),
        })
    }

    /// Spawns a host-side `HostTransportAcceptor` connected to this switchboard.
    pub fn host_acceptor(self: &Arc<Self>) -> Arc<MockHostAcceptor> {
        Arc::new(MockHostAcceptor {
            sb: Arc::clone(self),
        })
    }

    /// Closes the host acceptor channel so `HostSessionManager` stops cleanly.
    pub fn close_acceptor(&self) {
        self.inner.lock().unwrap().host_accept_tx = None;
    }
}

pub struct MockConnector {
    sb: Arc<MockSwitchboard>,
    expected_token: String,
}

#[async_trait]
impl TransportConnector for MockConnector {
    async fn connect_control(
        &self,
        config: TransportConnectConfig,
    ) -> Result<Box<dyn Transport>, TransportError> {
        self.sb.connect_calls.fetch_add(1, Ordering::Relaxed);
        if config.endpoint.relay_token != self.expected_token {
            return Err(TransportError::RelayAuthRejected {
                reason: "invalid relay_token".into(),
            });
        }

        let (h_tx, h_rx) = mpsc::channel(256);
        let (c_tx, c_rx) = mpsc::channel(256);

        let accept_tx = {
            let mut inner = self.sb.inner.lock().unwrap();
            if inner.link_severed {
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "simulated link cut",
                )));
            }
            inner.pairs.insert(
                config.conn_id,
                PeerPairEndpoints {
                    host_ctrl_tx: h_tx,
                    client_ctrl_tx: c_tx,
                    host_media_tx: None,
                    client_media_tx: None,
                },
            );
            inner.host_accept_tx.clone()
        };

        if let Some(tx) = accept_tx {
            let host_tr = MockTransport::new(
                Arc::clone(&self.sb),
                Role::Host,
                config.conn_id,
                RelayStatus::PeerPaired,
                h_rx,
            );
            let _ = tx.send(Box::new(host_tr)).await;
        }

        let client_tr = MockTransport::new(
            Arc::clone(&self.sb),
            Role::Client,
            config.conn_id,
            RelayStatus::PeerPaired,
            c_rx,
        );
        Ok(Box::new(client_tr))
    }
}

pub struct MockHostAcceptor {
    sb: Arc<MockSwitchboard>,
}

#[async_trait]
impl HostTransportAcceptor for MockHostAcceptor {
    async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
        let mut rx = self.sb.host_accept_rx.lock().await;
        rx.recv().await.ok_or(ClientError::Closed)
    }
}

pub struct MockTransport {
    sb: Arc<MockSwitchboard>,
    role: Role,
    conn_id: u64,
    initial_status: RelayStatus,
    ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
    media_rx: AsyncMutex<Option<mpsc::Receiver<TransportMessage>>>,
    media_open: AtomicBool,
    closed: AtomicBool,
    ctrl_stall: StallTracker,
    media_stall: StallTracker,
}

impl MockTransport {
    fn new(
        sb: Arc<MockSwitchboard>,
        role: Role,
        conn_id: u64,
        initial_status: RelayStatus,
        ctrl_rx: mpsc::Receiver<TransportMessage>,
    ) -> Self {
        Self {
            sb,
            role,
            conn_id,
            initial_status,
            ctrl_rx: AsyncMutex::new(ctrl_rx),
            media_rx: AsyncMutex::new(None),
            media_open: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            ctrl_stall: StallTracker::new(),
            media_stall: StallTracker::new(),
        }
    }
}

#[async_trait]
impl Transport for MockTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Mock
    }

    fn conn_id(&self) -> u64 {
        self.conn_id
    }

    fn initial_control_status(&self) -> RelayStatus {
        self.initial_status
    }

    fn is_media_open(&self) -> bool {
        self.media_open.load(Ordering::Acquire)
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if channel == Channel::Media && !self.is_media_open() {
            return Err(TransportError::MediaNotOpen);
        }

        let (peer_tx, stall_ms) = {
            let mut inner = self.sb.inner.lock().unwrap();
            if inner.link_severed {
                return Err(TransportError::PeerDisconnected {
                    reason: "link severed".into(),
                });
            }
            inner.observed.push(ObservedWirePacket {
                from_role: self.role,
                channel,
                bytes: record.to_vec(),
            });
            let stall = if channel == Channel::Media {
                inner.injected_media_stall_ms
            } else {
                0
            };
            let pair = inner
                .pairs
                .get(&self.conn_id)
                .ok_or(TransportError::Closed)?;
            let tx = match (self.role, channel) {
                (Role::Host, Channel::Control) => Some(pair.client_ctrl_tx.clone()),
                (Role::Client, Channel::Control) => Some(pair.host_ctrl_tx.clone()),
                (Role::Host, Channel::Media) => pair.client_media_tx.clone(),
                (Role::Client, Channel::Media) => pair.host_media_tx.clone(),
            };
            (tx, stall)
        };

        if stall_ms > 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        match channel {
            Channel::Control => self.ctrl_stall.record(stall_ms),
            Channel::Media => self.media_stall.record(stall_ms),
        }

        if let Some(tx) = peer_tx {
            let _ = tx
                .send(TransportMessage::WireRecord(Bytes::copy_from_slice(record)))
                .await;
        } else if channel == Channel::Media {
            // Peer may open Media milliseconds later; deliver once bound or drop if not open.
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let retry_tx = {
                    let inner = self.sb.inner.lock().unwrap();
                    inner.pairs.get(&self.conn_id).and_then(|p| match self.role {
                        Role::Host => p.client_media_tx.clone(),
                        Role::Client => p.host_media_tx.clone(),
                    })
                };
                if let Some(tx) = retry_tx {
                    let _ = tx
                        .send(TransportMessage::WireRecord(Bytes::copy_from_slice(record)))
                        .await;
                    break;
                }
            }
        }

        Ok(SendMetrics {
            send_stall_ms: stall_ms,
        })
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        match channel {
            Channel::Control => {
                let mut rx = self.ctrl_rx.lock().await;
                rx.recv().await.ok_or(TransportError::Closed)
            }
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                let mut guard = self.media_rx.lock().await;
                let rx = guard.as_mut().ok_or(TransportError::MediaNotOpen)?;
                rx.recv().await.ok_or(TransportError::Closed)
            }
        }
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if self.is_media_open() {
            return Err(TransportError::MediaAlreadyOpen);
        }

        let (m_tx, m_rx) = mpsc::channel(256);
        {
            let mut inner = self.sb.inner.lock().unwrap();
            let pair = inner
                .pairs
                .get_mut(&self.conn_id)
                .ok_or(TransportError::Closed)?;
            match self.role {
                Role::Host => pair.host_media_tx = Some(m_tx),
                Role::Client => pair.client_media_tx = Some(m_tx),
            }
        }
        *self.media_rx.lock().await = Some(m_rx);
        self.media_open.store(true, Ordering::Release);
        Ok(())
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        self.media_open.store(false, Ordering::Release);
        *self.media_rx.lock().await = None;
        let mut inner = self.sb.inner.lock().unwrap();
        if let Some(pair) = inner.pairs.get_mut(&self.conn_id) {
            match self.role {
                Role::Host => pair.host_media_tx = None,
                Role::Client => pair.client_media_tx = None,
            }
        }
        Ok(())
    }

    fn stall_metrics(&self, channel: Channel) -> StallMetrics {
        match channel {
            Channel::Control => self.ctrl_stall.snapshot(),
            Channel::Media => self.media_stall.snapshot(),
        }
    }

    fn take_media_peak_stall_ms(&self) -> u64 {
        self.media_stall.take_peak_ms()
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.closed.store(true, Ordering::Release);
        let _ = self.close_media().await;
        let mut inner = self.sb.inner.lock().unwrap();
        if let Some(pair) = inner.pairs.remove(&self.conn_id) {
            let peer_ctrl = match self.role {
                Role::Host => pair.client_ctrl_tx,
                Role::Client => pair.host_ctrl_tx,
            };
            let _ = peer_ctrl.try_send(TransportMessage::RelayNotice(RelayReply {
                status: RelayStatus::PeerDisconnected,
                reason: "peer closed transport".into(),
            }));
        }
        Ok(())
    }
}

// ============================================================================
// StandbyRelayMock: faithful RelayHub standby/active_pair/pending_clients mock
// ============================================================================

struct StandbyWaitingHost {
    generation: u64,
    ctrl_tx: mpsc::Sender<TransportMessage>,
}

struct StandbyWaitingClient {
    conn_id: u64,
    ctrl_tx: mpsc::Sender<TransportMessage>,
}

struct StandbyPair {
    host_generation: u64,
    client_conn_id: u64,
    host_ctrl_tx: mpsc::Sender<TransportMessage>,
    client_ctrl_tx: mpsc::Sender<TransportMessage>,
    host_media_tx: Option<mpsc::Sender<TransportMessage>>,
    client_media_tx: Option<mpsc::Sender<TransportMessage>>,
}

struct StandbyRelayInner {
    host_standby: Option<StandbyWaitingHost>,
    pending_clients: VecDeque<StandbyWaitingClient>,
    active_pair: Option<StandbyPair>,
    extra_pairs: BTreeMap<u64, StandbyPair>,
    link_severed: bool,
    observed: Vec<ObservedWirePacket>,
}

impl StandbyRelayInner {
    fn owns_paired_conn(&self, conn_id: u64) -> bool {
        self.active_pair
            .as_ref()
            .is_some_and(|p| p.client_conn_id == conn_id)
            || self.extra_pairs.contains_key(&conn_id)
    }

    fn pop_non_colliding_pending_client(&mut self) -> Option<StandbyWaitingClient> {
        let pos = self
            .pending_clients
            .iter()
            .position(|c| !self.owns_paired_conn(c.conn_id))?;
        self.pending_clients.remove(pos)
    }

    fn insert_pair(&mut self, pair: StandbyPair) {
        if self.active_pair.is_none() {
            self.active_pair = Some(pair);
        } else {
            self.extra_pairs.insert(pair.client_conn_id, pair);
        }
    }

    fn find_pair(&self, role: Role, generation: u64, conn_id: u64) -> Option<&StandbyPair> {
        let matches = |p: &StandbyPair| match role {
            Role::Host => p.host_generation == generation,
            Role::Client => p.client_conn_id == conn_id,
        };
        if self.active_pair.as_ref().is_some_and(matches) {
            return self.active_pair.as_ref();
        }
        self.extra_pairs.values().find(|p| matches(p))
    }

    fn find_pair_mut(
        &mut self,
        role: Role,
        generation: u64,
        conn_id: u64,
    ) -> Option<&mut StandbyPair> {
        let matches = |p: &StandbyPair| match role {
            Role::Host => p.host_generation == generation,
            Role::Client => p.client_conn_id == conn_id,
        };
        if self.active_pair.as_ref().is_some_and(matches) {
            return self.active_pair.as_mut();
        }
        self.extra_pairs.values_mut().find(|p| matches(p))
    }
}

/// Faithful in-memory mock of `RelayHub`'s `conn_id = 0` `host_standby`, `active_pair`,
/// `extra_pairs` (T4-09 Live Standby Pairing), `pending_clients`, and `ReplacedByNewSession`
/// kick semantics.
pub struct StandbyRelayMock {
    inner: Mutex<StandbyRelayInner>,
    expected_token: String,
    wrap_with_lan: bool,
    next_gen: AtomicU64,
    host_connect_calls: AtomicU64,
    client_connect_calls: AtomicU64,
    standby_kicks: AtomicU64,
}

impl StandbyRelayMock {
    pub fn new(expected_token: impl Into<String>, wrap_with_lan: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StandbyRelayInner {
                host_standby: None,
                pending_clients: VecDeque::new(),
                active_pair: None,
                extra_pairs: BTreeMap::new(),
                link_severed: false,
                observed: Vec::new(),
            }),
            expected_token: expected_token.into(),
            wrap_with_lan,
            next_gen: AtomicU64::new(1),
            host_connect_calls: AtomicU64::new(0),
            client_connect_calls: AtomicU64::new(0),
            standby_kicks: AtomicU64::new(0),
        })
    }

    pub fn host_connect_calls(&self) -> u64 {
        self.host_connect_calls.load(Ordering::Relaxed)
    }

    pub fn client_connect_calls(&self) -> u64 {
        self.client_connect_calls.load(Ordering::Relaxed)
    }

    pub fn standby_kicks(&self) -> u64 {
        self.standby_kicks.load(Ordering::Relaxed)
    }

    pub fn has_host_standby(&self) -> bool {
        self.inner.lock().unwrap().host_standby.is_some()
    }

    pub fn connector(self: &Arc<Self>) -> Arc<StandbyRelayConnector> {
        Arc::new(StandbyRelayConnector {
            mock: Arc::clone(self),
        })
    }

    pub fn observed_records(&self) -> Vec<ObservedWirePacket> {
        self.inner.lock().unwrap().observed.clone()
    }

    pub fn clear_observed(&self) {
        self.inner.lock().unwrap().observed.clear();
    }

    pub fn set_link_severed(&self, severed: bool) {
        let to_notify = {
            let mut inner = self.inner.lock().unwrap();
            inner.link_severed = severed;
            if severed {
                let mut txs = Vec::new();
                if let Some(h) = inner.host_standby.take() {
                    txs.push(h.ctrl_tx);
                }
                while let Some(c) = inner.pending_clients.pop_front() {
                    txs.push(c.ctrl_tx);
                }
                if let Some(p) = inner.active_pair.take() {
                    txs.push(p.host_ctrl_tx);
                    txs.push(p.client_ctrl_tx);
                }
                for (_, p) in std::mem::take(&mut inner.extra_pairs) {
                    txs.push(p.host_ctrl_tx);
                    txs.push(p.client_ctrl_tx);
                }
                txs
            } else {
                Vec::new()
            }
        };
        for tx in to_notify {
            let _ = tx.try_send(TransportMessage::RelayNotice(RelayReply {
                status: RelayStatus::PeerDisconnected,
                reason: "simulated 3s link cut".into(),
            }));
        }
    }
}

pub struct StandbyRelayConnector {
    mock: Arc<StandbyRelayMock>,
}

#[async_trait]
impl TransportConnector for StandbyRelayConnector {
    async fn connect_control(
        &self,
        config: TransportConnectConfig,
    ) -> Result<Box<dyn Transport>, TransportError> {
        if config.endpoint.relay_token != self.mock.expected_token {
            return Err(TransportError::RelayAuthRejected {
                reason: "invalid relay_token".into(),
            });
        }

        let generation = self.mock.next_gen.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(256);

        let (initial_status, notify_peer) = {
            let mut inner = self.mock.inner.lock().unwrap();
            if inner.link_severed {
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "simulated link cut",
                )));
            }
            match config.role {
                Role::Host => {
                    self.mock.host_connect_calls.fetch_add(1, Ordering::Relaxed);
                    if let Some(pending) = inner.pop_non_colliding_pending_client() {
                        let client_tx = pending.ctrl_tx.clone();
                        inner.insert_pair(StandbyPair {
                            host_generation: generation,
                            client_conn_id: pending.conn_id,
                            host_ctrl_tx: tx,
                            client_ctrl_tx: pending.ctrl_tx,
                            host_media_tx: None,
                            client_media_tx: None,
                        });
                        (
                            RelayStatus::PeerPaired,
                            Some((
                                client_tx,
                                RelayReply {
                                    status: RelayStatus::PeerPaired,
                                    reason: "paired".into(),
                                },
                            )),
                        )
                    } else {
                        let kicked = inner.host_standby.replace(StandbyWaitingHost {
                            generation,
                            ctrl_tx: tx,
                        });
                        if kicked.is_some() {
                            self.mock.standby_kicks.fetch_add(1, Ordering::Relaxed);
                        }
                        (
                            RelayStatus::RegisteredWaiting,
                            kicked.map(|k| {
                                (
                                    k.ctrl_tx,
                                    RelayReply {
                                        status: RelayStatus::ReplacedByNewSession,
                                        reason: "replaced by newer host standby".into(),
                                    },
                                )
                            }),
                        )
                    }
                }
                Role::Client => {
                    self.mock.client_connect_calls.fetch_add(1, Ordering::Relaxed);
                    if !inner.owns_paired_conn(config.conn_id) {
                        if let Some(host) = inner.host_standby.take() {
                            let host_tx = host.ctrl_tx.clone();
                            inner.insert_pair(StandbyPair {
                                host_generation: host.generation,
                                client_conn_id: config.conn_id,
                                host_ctrl_tx: host.ctrl_tx,
                                client_ctrl_tx: tx,
                                host_media_tx: None,
                                client_media_tx: None,
                            });
                            (
                                RelayStatus::PeerPaired,
                                Some((
                                    host_tx,
                                    RelayReply {
                                        status: RelayStatus::PeerPaired,
                                        reason: "paired".into(),
                                    },
                                )),
                            )
                        } else {
                            let replaced = inner
                                .pending_clients
                                .iter()
                                .position(|c| c.conn_id == config.conn_id)
                                .and_then(|pos| inner.pending_clients.remove(pos));
                            inner.pending_clients.push_back(StandbyWaitingClient {
                                conn_id: config.conn_id,
                                ctrl_tx: tx,
                            });
                            (
                                RelayStatus::RegisteredWaiting,
                                replaced.map(|old| {
                                    (
                                        old.ctrl_tx,
                                        RelayReply {
                                            status: RelayStatus::ReplacedByNewSession,
                                            reason: "replaced pending client".into(),
                                        },
                                    )
                                }),
                            )
                        }
                    } else {
                        let replaced = inner
                            .pending_clients
                            .iter()
                            .position(|c| c.conn_id == config.conn_id)
                            .and_then(|pos| inner.pending_clients.remove(pos));
                        inner.pending_clients.push_back(StandbyWaitingClient {
                            conn_id: config.conn_id,
                            ctrl_tx: tx,
                        });
                        (
                            RelayStatus::RegisteredWaiting,
                            replaced.map(|old| {
                                (
                                    old.ctrl_tx,
                                    RelayReply {
                                        status: RelayStatus::ReplacedByNewSession,
                                        reason: "replaced pending client".into(),
                                    },
                                )
                            }),
                        )
                    }
                }
            }
        };

        if let Some((peer_tx, notice)) = notify_peer {
            let _ = peer_tx.send(TransportMessage::RelayNotice(notice)).await;
        }

        let tr = StandbyTransport {
            mock: Arc::clone(&self.mock),
            role: config.role,
            conn_id: config.conn_id,
            generation,
            initial_status,
            ctrl_rx: AsyncMutex::new(rx),
            media_rx: AsyncMutex::new(None),
            media_open: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            ctrl_stall: StallTracker::new(),
            media_stall: StallTracker::new(),
        };
        if self.mock.wrap_with_lan {
            Ok(Box::new(LanTransport::from_connect_config(
                Arc::new(tr),
                &config,
            )))
        } else {
            Ok(Box::new(tr))
        }
    }
}

pub struct StandbyTransport {
    mock: Arc<StandbyRelayMock>,
    role: Role,
    conn_id: u64,
    generation: u64,
    initial_status: RelayStatus,
    ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
    media_rx: AsyncMutex<Option<mpsc::Receiver<TransportMessage>>>,
    media_open: AtomicBool,
    closed: AtomicBool,
    ctrl_stall: StallTracker,
    media_stall: StallTracker,
}

#[async_trait]
impl Transport for StandbyTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Mock
    }

    fn conn_id(&self) -> u64 {
        self.conn_id
    }

    fn initial_control_status(&self) -> RelayStatus {
        self.initial_status
    }

    fn is_media_open(&self) -> bool {
        self.media_open.load(Ordering::Acquire)
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if channel == Channel::Media && !self.is_media_open() {
            return Err(TransportError::MediaNotOpen);
        }

        let peer_tx = {
            let mut inner = self.mock.inner.lock().unwrap();
            if inner.link_severed {
                return Err(TransportError::PeerDisconnected {
                    reason: "link severed".into(),
                });
            }
            inner.observed.push(ObservedWirePacket {
                from_role: self.role,
                channel,
                bytes: record.to_vec(),
            });
            let pair = inner
                .find_pair(self.role, self.generation, self.conn_id)
                .ok_or(TransportError::Closed)?;
            match (self.role, channel) {
                (Role::Host, Channel::Control) => Some(pair.client_ctrl_tx.clone()),
                (Role::Client, Channel::Control) => Some(pair.host_ctrl_tx.clone()),
                (Role::Host, Channel::Media) => pair.client_media_tx.clone(),
                (Role::Client, Channel::Media) => pair.host_media_tx.clone(),
            }
        };

        if let Some(tx) = peer_tx {
            let _ = tx
                .send(TransportMessage::WireRecord(Bytes::copy_from_slice(record)))
                .await;
        } else if channel == Channel::Media {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let retry_tx = {
                    let inner = self.mock.inner.lock().unwrap();
                    inner
                        .find_pair(self.role, self.generation, self.conn_id)
                        .and_then(|pair| match self.role {
                            Role::Host => pair.client_media_tx.clone(),
                            Role::Client => pair.host_media_tx.clone(),
                        })
                };
                if let Some(tx) = retry_tx {
                    let _ = tx
                        .send(TransportMessage::WireRecord(Bytes::copy_from_slice(record)))
                        .await;
                    break;
                }
            }
        }

        match channel {
            Channel::Control => self.ctrl_stall.record(0),
            Channel::Media => self.media_stall.record(0),
        }
        Ok(SendMetrics { send_stall_ms: 0 })
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        match channel {
            Channel::Control => {
                let mut rx = self.ctrl_rx.lock().await;
                rx.recv().await.ok_or(TransportError::Closed)
            }
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                let mut guard = self.media_rx.lock().await;
                let rx = guard.as_mut().ok_or(TransportError::MediaNotOpen)?;
                rx.recv().await.ok_or(TransportError::Closed)
            }
        }
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if self.is_media_open() {
            return Err(TransportError::MediaAlreadyOpen);
        }

        let (m_tx, m_rx) = mpsc::channel(256);
        {
            let mut inner = self.mock.inner.lock().unwrap();
            let pair = inner
                .find_pair_mut(self.role, self.generation, self.conn_id)
                .ok_or(TransportError::Closed)?;
            match self.role {
                Role::Host => pair.host_media_tx = Some(m_tx),
                Role::Client => pair.client_media_tx = Some(m_tx),
            }
        }
        *self.media_rx.lock().await = Some(m_rx);
        self.media_open.store(true, Ordering::Release);
        Ok(())
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        self.media_open.store(false, Ordering::Release);
        *self.media_rx.lock().await = None;
        let mut inner = self.mock.inner.lock().unwrap();
        if let Some(pair) = inner.find_pair_mut(self.role, self.generation, self.conn_id) {
            match self.role {
                Role::Host => pair.host_media_tx = None,
                Role::Client => pair.client_media_tx = None,
            }
        }
        Ok(())
    }

    fn stall_metrics(&self, channel: Channel) -> StallMetrics {
        match channel {
            Channel::Control => self.ctrl_stall.snapshot(),
            Channel::Media => self.media_stall.snapshot(),
        }
    }

    fn take_media_peak_stall_ms(&self) -> u64 {
        self.media_stall.take_peak_ms()
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.closed.store(true, Ordering::Release);
        let _ = self.close_media().await;
        let mut notices: Vec<(mpsc::Sender<TransportMessage>, RelayStatus, &'static str)> =
            Vec::new();
        {
            let mut inner = self.mock.inner.lock().unwrap();
            match self.role {
                Role::Host => {
                    if inner
                        .host_standby
                        .as_ref()
                        .is_some_and(|h| h.generation == self.generation)
                    {
                        inner.host_standby = None;
                    } else if inner
                        .active_pair
                        .as_ref()
                        .is_some_and(|p| p.host_generation == self.generation)
                    {
                        let pair = inner.active_pair.take().unwrap();
                        if !inner.extra_pairs.is_empty() {
                            notices.push((
                                pair.client_ctrl_tx,
                                RelayStatus::ReplacedByNewSession,
                                "session replaced by newer host session",
                            ));
                            if let Some(next_cid) = inner.extra_pairs.keys().next().copied() {
                                if let Some(promoted) = inner.extra_pairs.remove(&next_cid) {
                                    inner.active_pair = Some(promoted);
                                }
                            }
                        } else {
                            notices.push((
                                pair.client_ctrl_tx,
                                RelayStatus::PeerDisconnected,
                                "host disconnected",
                            ));
                        }
                    } else if let Some(cid) = inner.extra_pairs.iter().find_map(|(&cid, p)| {
                        if p.host_generation == self.generation {
                            Some(cid)
                        } else {
                            None
                        }
                    }) {
                        let pair = inner.extra_pairs.remove(&cid).unwrap();
                        notices.push((
                            pair.client_ctrl_tx,
                            RelayStatus::PeerDisconnected,
                            "host disconnected",
                        ));
                    }
                }
                Role::Client => {
                    inner
                        .pending_clients
                        .retain(|c| c.conn_id != self.conn_id);
                    let taken_pair = if inner
                        .active_pair
                        .as_ref()
                        .is_some_and(|p| p.client_conn_id == self.conn_id)
                    {
                        inner.active_pair.take()
                    } else {
                        inner.extra_pairs.remove(&self.conn_id)
                    };
                    if let Some(pair) = taken_pair {
                        if let Some(next_client) = inner.pop_non_colliding_pending_client() {
                            let next_conn_id = next_client.conn_id;
                            notices.push((
                                pair.host_ctrl_tx.clone(),
                                RelayStatus::PeerDisconnected,
                                "client disconnected",
                            ));
                            notices.push((
                                pair.host_ctrl_tx.clone(),
                                RelayStatus::PeerPaired,
                                "peer paired",
                            ));
                            notices.push((
                                next_client.ctrl_tx.clone(),
                                RelayStatus::PeerPaired,
                                "peer paired",
                            ));
                            inner.insert_pair(StandbyPair {
                                host_generation: pair.host_generation,
                                client_conn_id: next_conn_id,
                                host_ctrl_tx: pair.host_ctrl_tx,
                                client_ctrl_tx: next_client.ctrl_tx,
                                host_media_tx: None,
                                client_media_tx: None,
                            });
                        } else if inner.host_standby.is_none() {
                            notices.push((
                                pair.host_ctrl_tx.clone(),
                                RelayStatus::PeerDisconnected,
                                "client disconnected",
                            ));
                            inner.host_standby = Some(StandbyWaitingHost {
                                generation: pair.host_generation,
                                ctrl_tx: pair.host_ctrl_tx,
                            });
                        } else {
                            // Newer host_standby already exists: do NOT overwrite it.
                            // Drop `pair.host_ctrl_tx` after sending PeerDisconnected so it closes cleanly.
                            notices.push((
                                pair.host_ctrl_tx,
                                RelayStatus::PeerDisconnected,
                                "client disconnected",
                            ));
                        }
                    }
                }
            }
        }
        for (tx, status, reason) in notices {
            let _ = tx.try_send(TransportMessage::RelayNotice(RelayReply {
                status,
                reason: reason.into(),
            }));
        }
        Ok(())
    }
}
