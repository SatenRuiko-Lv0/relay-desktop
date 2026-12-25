use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

use core_client::{
    ClientError, HostSessionManager, HostTransportAcceptor, InMemoryCredentialStore,
    InMemoryTrustStoreRepo, InputEvent, SessionConfig, SessionEvent,
};
use core_client_ffi::bridge::{self, CallbackDispatcher, CallbackItem};
use core_client_ffi::{
    parse_pairing_bundle, parse_relay_config, parse_transport_mode, FfiAudioCodec, FfiAudioConfig,
    FfiAudioFrame, FfiClientCapabilities, FfiCursorImage, FfiCursorState, FfiDisplayConfig,
    FfiError, FfiGeoPolicyMode, FfiIdrReason, FfiMouseButton, FfiQualityConfig, FfiRelayConfig,
    FfiRelayGeoPolicyStatus, FfiSessionState, FfiSessionStats, FfiTouchPhase, FfiTouchPoint,
    FfiTransportKind, FfiTransportMode, FfiVideoCodec, FfiVideoConfig, FfiVideoFrame,
    FfiVpsRegion, SessionController, SessionListener,
};
use core_proto::{
    AudioCodec, AudioConfig, AudioFrame, Channel, ClipboardSync, CursorImage, CursorState,
    IdrReason, IdentityKeypair, PairingBundle, RelayEndpointConfig, RelayReply, RelayStatus, Role,
    VideoCodec, VideoConfig, VideoFrame,
};
use core_transport::{
    SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig, TransportConnector,
    TransportError, TransportKind, TransportMessage,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!(
                "ffi-{name}-{}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
        std::fs::create_dir_all(&base).unwrap();
        Self { path: base }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_test_endpoint(token: &str) -> RelayEndpointConfig {
    let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let params = CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "10.0.2.2".to_string(),
    ])
    .unwrap();
    let cert = params.self_signed(&kp).unwrap();
    let sha: [u8; 32] = Sha256::digest(cert.der().as_ref()).into();
    RelayEndpointConfig {
        wss_url: "wss://10.0.2.2:8443/v1/connect".into(),
        quic_addr: Some("10.0.2.2:8444".into()),
        relay_token: token.into(),
        tls_sha256: Some(sha),
        allow_insecure_local: false,
        noise_pub: None,
    }
}

fn fast_session_config() -> SessionConfig {
    let mut cfg = SessionConfig {
        heartbeat_interval: Duration::from_millis(120),
        heartbeat_timeout: Duration::from_millis(2_000),
        handshake_timeout: Duration::from_secs(2),
        peer_wait_timeout: Duration::from_secs(2),
        enable_lan_probe: false,
        ..Default::default()
    };
    cfg.reconnect.initial_delay = Duration::from_millis(50);
    cfg.reconnect.max_delay = Duration::from_millis(150);
    cfg.reconnect.jitter_ratio = 0.0;
    cfg
}

// ============================================================================
// Minimal In-Memory Loopback Switchboard for Testing SessionController + Host
// ============================================================================

struct PairEndpoints {
    host_ctrl_tx: mpsc::Sender<TransportMessage>,
    client_ctrl_tx: mpsc::Sender<TransportMessage>,
    host_media_tx: Option<mpsc::Sender<TransportMessage>>,
    client_media_tx: Option<mpsc::Sender<TransportMessage>>,
}

struct SwitchboardInner {
    pairs: HashMap<u64, PairEndpoints>,
    host_accept_tx: Option<mpsc::Sender<Box<dyn Transport>>>,
}

struct LoopbackSwitchboard {
    inner: Mutex<SwitchboardInner>,
    host_accept_rx: AsyncMutex<mpsc::Receiver<Box<dyn Transport>>>,
    expected_token: String,
    connect_calls: AtomicU64,
    connect_delay_ms: AtomicU64,
    close_delay_ms: AtomicU64,
}

impl LoopbackSwitchboard {
    fn new(expected_token: impl Into<String>) -> Arc<Self> {
        let (tx, rx) = mpsc::channel(64);
        Arc::new(Self {
            inner: Mutex::new(SwitchboardInner {
                pairs: HashMap::new(),
                host_accept_tx: Some(tx),
            }),
            host_accept_rx: AsyncMutex::new(rx),
            expected_token: expected_token.into(),
            connect_calls: AtomicU64::new(0),
            connect_delay_ms: AtomicU64::new(0),
            close_delay_ms: AtomicU64::new(0),
        })
    }

    fn connector(self: &Arc<Self>) -> Arc<dyn TransportConnector> {
        Arc::new(LoopbackConnector {
            sb: Arc::clone(self),
        })
    }

    fn acceptor(self: &Arc<Self>) -> Arc<dyn HostTransportAcceptor> {
        Arc::new(LoopbackAcceptor {
            sb: Arc::clone(self),
        })
    }

    fn close_acceptor(&self) {
        self.inner.lock().unwrap().host_accept_tx = None;
    }
}

struct LoopbackConnector {
    sb: Arc<LoopbackSwitchboard>,
}

#[async_trait]
impl TransportConnector for LoopbackConnector {
    async fn connect_control(
        &self,
        config: TransportConnectConfig,
    ) -> Result<Box<dyn Transport>, TransportError> {
        self.sb.connect_calls.fetch_add(1, Ordering::Relaxed);
        let delay = self.sb.connect_delay_ms.load(Ordering::Acquire);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if config.endpoint.relay_token != self.sb.expected_token {
            return Err(TransportError::RelayAuthRejected {
                reason: "invalid relay_token".into(),
            });
        }

        let (h_tx, h_rx) = mpsc::channel(256);
        let (c_tx, c_rx) = mpsc::channel(256);

        let accept_tx = {
            let mut inner = self.sb.inner.lock().unwrap();
            inner.pairs.insert(
                config.conn_id,
                PairEndpoints {
                    host_ctrl_tx: h_tx,
                    client_ctrl_tx: c_tx,
                    host_media_tx: None,
                    client_media_tx: None,
                },
            );
            inner.host_accept_tx.clone()
        };

        if let Some(tx) = accept_tx {
            let host_tr = LoopbackTransport::new(
                Arc::clone(&self.sb),
                Role::Host,
                config.conn_id,
                h_rx,
            );
            let _ = tx.send(Box::new(host_tr)).await;
        }

        let client_tr = LoopbackTransport::new(
            Arc::clone(&self.sb),
            Role::Client,
            config.conn_id,
            c_rx,
        );
        Ok(Box::new(client_tr))
    }
}

struct LoopbackAcceptor {
    sb: Arc<LoopbackSwitchboard>,
}

#[async_trait]
impl HostTransportAcceptor for LoopbackAcceptor {
    async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
        let mut rx = self.sb.host_accept_rx.lock().await;
        rx.recv().await.ok_or(ClientError::Closed)
    }
}

struct LoopbackTransport {
    sb: Arc<LoopbackSwitchboard>,
    role: Role,
    conn_id: u64,
    ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
    media_rx: AsyncMutex<Option<mpsc::Receiver<TransportMessage>>>,
    media_open: AtomicBool,
    closed: AtomicBool,
    ctrl_stall: StallTracker,
    media_stall: StallTracker,
}

impl LoopbackTransport {
    fn new(
        sb: Arc<LoopbackSwitchboard>,
        role: Role,
        conn_id: u64,
        ctrl_rx: mpsc::Receiver<TransportMessage>,
    ) -> Self {
        Self {
            sb,
            role,
            conn_id,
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
impl Transport for LoopbackTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Mock
    }

    fn conn_id(&self) -> u64 {
        self.conn_id
    }

    fn initial_control_status(&self) -> RelayStatus {
        RelayStatus::PeerPaired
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
            let inner = self.sb.inner.lock().unwrap();
            let pair = inner
                .pairs
                .get(&self.conn_id)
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
        let delay = self.sb.close_delay_ms.load(Ordering::Acquire);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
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
// Recording SessionListener Test Double
// ============================================================================

#[derive(Default)]
struct RecordedEvents {
    states: Vec<FfiSessionState>,
    video_configs: Vec<FfiVideoConfig>,
    video_frames: Vec<FfiVideoFrame>,
    audio_configs: Vec<FfiAudioConfig>,
    audio_frames: Vec<FfiAudioFrame>,
    cursor_states: Vec<FfiCursorState>,
    cursor_images: Vec<FfiCursorImage>,
    clipboards: Vec<(u64, String)>,
    monitor_lists: Vec<core_client_ffi::FfiMonitorList>,
    stats: Vec<FfiSessionStats>,
    errors: Vec<FfiError>,
}

#[derive(Default)]
struct RecordingListener {
    inner: Mutex<RecordedEvents>,
    cvar: Condvar,
}

impl RecordingListener {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn wait_until<F>(&self, timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut(&RecordedEvents) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.lock().unwrap();
        while !pred(&guard) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next_guard, res) = self.cvar.wait_timeout(guard, deadline - now).unwrap();
            guard = next_guard;
            if res.timed_out() {
                return pred(&guard);
            }
        }
        true
    }

    fn snapshot(&self) -> RecordedEvents {
        let g = self.inner.lock().unwrap();
        RecordedEvents {
            states: g.states.clone(),
            video_configs: g.video_configs.clone(),
            video_frames: g.video_frames.clone(),
            audio_configs: g.audio_configs.clone(),
            audio_frames: g.audio_frames.clone(),
            cursor_states: g.cursor_states.clone(),
            cursor_images: g.cursor_images.clone(),
            clipboards: g.clipboards.clone(),
            monitor_lists: g.monitor_lists.clone(),
            stats: g.stats.clone(),
            errors: g.errors.clone(),
        }
    }
}

struct ListenerAdapter(Arc<RecordingListener>);

impl SessionListener for ListenerAdapter {
    fn on_state_changed(&self, state: FfiSessionState) {
        self.0.inner.lock().unwrap().states.push(state);
        self.0.cvar.notify_all();
    }

    fn on_video_config(&self, config: FfiVideoConfig) {
        self.0.inner.lock().unwrap().video_configs.push(config);
        self.0.cvar.notify_all();
    }

    fn on_video_frame(&self, frame: FfiVideoFrame) {
        self.0.inner.lock().unwrap().video_frames.push(frame);
        self.0.cvar.notify_all();
    }

    fn on_audio_config(&self, config: FfiAudioConfig) {
        self.0.inner.lock().unwrap().audio_configs.push(config);
        self.0.cvar.notify_all();
    }

    fn on_audio_frame(&self, frame: FfiAudioFrame) {
        self.0.inner.lock().unwrap().audio_frames.push(frame);
        self.0.cvar.notify_all();
    }

    fn on_cursor_state(&self, state: FfiCursorState) {
        self.0.inner.lock().unwrap().cursor_states.push(state);
        self.0.cvar.notify_all();
    }

    fn on_cursor_image(&self, image: FfiCursorImage) {
        self.0.inner.lock().unwrap().cursor_images.push(image);
        self.0.cvar.notify_all();
    }

    fn on_clipboard(&self, seq_hash: u64, text: String) {
        self.0.inner.lock().unwrap().clipboards.push((seq_hash, text));
        self.0.cvar.notify_all();
    }

    fn on_monitor_list(&self, list: core_client_ffi::FfiMonitorList) {
        self.0.inner.lock().unwrap().monitor_lists.push(list);
        self.0.cvar.notify_all();
    }

    fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}

    fn on_stats(&self, stats: FfiSessionStats) {
        self.0.inner.lock().unwrap().stats.push(stats);
        self.0.cvar.notify_all();
    }

    fn on_error(&self, error: FfiError) {
        self.0.inner.lock().unwrap().errors.push(error);
        self.0.cvar.notify_all();
    }
}

fn assert_all_senders_not_connected(ctrl: &SessionController) {
    assert_eq!(ctrl.send_mouse_move_rel(10, -5), Err(FfiError::NotConnected));
    assert_eq!(ctrl.send_mouse_move_abs(100, 200), Err(FfiError::NotConnected));
    assert_eq!(
        ctrl.send_mouse_button(FfiMouseButton::Left, true),
        Err(FfiError::NotConnected)
    );
    assert_eq!(ctrl.send_mouse_wheel(0, 120), Err(FfiError::NotConnected));
    assert_eq!(
        ctrl.send_touch_event(vec![FfiTouchPoint {
            id: 1,
            phase: FfiTouchPhase::Down,
            x: 100,
            y: 200,
        }]),
        Err(FfiError::NotConnected)
    );
    assert_eq!(
        ctrl.send_key_event(0x1e, 0x41, true, 0),
        Err(FfiError::NotConnected)
    );
    assert_eq!(
        ctrl.send_unicode_text("你好".into()),
        Err(FfiError::NotConnected)
    );
    assert_eq!(
        ctrl.send_unicode_text(String::new()),
        Err(FfiError::NotConnected)
    );
    assert_eq!(
        ctrl.send_clipboard(7, "clip".into()),
        Err(FfiError::NotConnected)
    );
    assert_eq!(
        ctrl.send_display_config(FfiDisplayConfig {
            target_width: 1920,
            target_height: 1080,
            fps: 60,
            privacy_screen: false,
            virtual_display: false,
        }),
        Err(FfiError::NotConnected)
    );
    assert_eq!(
        ctrl.send_quality_config(FfiQualityConfig {
            max_bitrate_kbps: 8_000,
            min_bitrate_kbps: 500,
            prefer_codec: FfiVideoCodec::H264,
        }),
        Err(FfiError::NotConnected)
    );
    assert_eq!(ctrl.send_media_ack(1, 2, 0), Err(FfiError::NotConnected));
    assert_eq!(
        ctrl.request_idr(FfiIdrReason::Initial),
        Err(FfiError::NotConnected)
    );
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn uri_and_transport_mode_parsers_handle_valid_and_malformed_inputs_without_panic() {
    let endpoint = make_test_endpoint("tok-abc-123");
    let cfg_uri = endpoint.to_uri().unwrap();
    let parsed_cfg = parse_relay_config(cfg_uri).unwrap();
    assert_eq!(parsed_cfg.wss_url, endpoint.wss_url);
    assert_eq!(parsed_cfg.quic_addr, endpoint.quic_addr);
    assert_eq!(parsed_cfg.relay_token, endpoint.relay_token);
    assert_eq!(
        parsed_cfg.tls_sha256,
        endpoint.tls_sha256.map(|s| s.to_vec())
    );
    assert!(!parsed_cfg.allow_insecure_local);

    let bundle = PairingBundle {
        room_id: "room-001".into(),
        pairing_code: "ABCD1234".into(),
        host_id_pub: [0x42; 32],
        relay_config: endpoint.clone(),
    };
    let pair_uri = bundle.to_uri().unwrap();
    let parsed_bundle = parse_pairing_bundle(pair_uri).unwrap();
    assert_eq!(parsed_bundle.room_id, "room-001");
    assert_eq!(parsed_bundle.pairing_code, "ABCD1234");
    assert_eq!(parsed_bundle.host_id_pub, vec![0x42; 32]);

    // Empty, malformed, truncated, bad scheme, and oversized URIs must fail cleanly.
    let huge_cfg = format!("rp-cfg://v1/{}", "A".repeat(70_000));
    for bad in ["", "   ", "http://example.com", "rp-cfg://v1/", "rp-cfg://v1/!!!", &huge_cfg] {
        assert!(
            matches!(parse_relay_config(bad.to_string()), Err(FfiError::InvalidUri { .. })),
            "expected InvalidUri for '{bad}'"
        );
    }

    let huge_pair = format!("rp-pair://v1/{}", "A".repeat(70_000));
    for bad in ["", "rp-cfg://v1/abc", "rp-pair://v1/", "rp-pair://v1/***", &huge_pair] {
        assert!(
            matches!(parse_pairing_bundle(bad.to_string()), Err(FfiError::InvalidUri { .. })),
            "expected InvalidUri for '{bad}'"
        );
    }

    assert_eq!(parse_transport_mode(0), Ok(FfiTransportMode::Auto));
    assert_eq!(parse_transport_mode(1), Ok(FfiTransportMode::ForceWss));
    assert_eq!(parse_transport_mode(2), Ok(FfiTransportMode::ForceQuic));
    assert_eq!(parse_transport_mode(3), Ok(FfiTransportMode::TcpRelay));
    assert_eq!(parse_transport_mode(4), Ok(FfiTransportMode::NoiseUdp));
    for bad_mode in [-1, 5, 255, i32::MIN, i32::MAX] {
        assert_eq!(
            parse_transport_mode(bad_mode),
            Err(FfiError::InvalidTransportMode { value: bad_mode })
        );
    }
}

#[test]
fn controller_storage_errors_and_pre_connect_senders() {
    let listener = RecordingListener::new();
    let empty_err = SessionController::new("   ".into(), Box::new(ListenerAdapter(listener.clone())));
    assert!(matches!(empty_err, Err(FfiError::Storage { .. })));

    let mem_ctrl = SessionController::new_in_memory(Box::new(ListenerAdapter(listener.clone())));
    assert_eq!(mem_ctrl.state(), FfiSessionState::Disconnected);
    assert_eq!(mem_ctrl.transport_mode(), FfiTransportMode::Auto);
    assert_eq!(mem_ctrl.device_id().unwrap().len(), 16);
    assert!(mem_ctrl.list_paired_hosts().unwrap().is_empty());
    assert!(!mem_ctrl.remove_paired_host("missing".into()).unwrap());

    assert_eq!(
        mem_ctrl.set_transport_mode_raw(99),
        Err(FfiError::InvalidTransportMode { value: 99 })
    );
    assert_eq!(mem_ctrl.transport_mode(), FfiTransportMode::Auto);
    mem_ctrl.set_transport_mode_raw(1).unwrap();
    assert_eq!(mem_ctrl.transport_mode(), FfiTransportMode::ForceWss);

    // Capabilities validation (> 8 codecs rejected).
    let bad_caps = FfiClientCapabilities {
        supported_codecs: vec![FfiVideoCodec::H264; 9],
        screen_width: 1080,
        screen_height: 2400,
        refresh_hz: 120,
        dpi: 420,
    };
    assert!(matches!(
        mem_ctrl.set_capabilities(bad_caps),
        Err(FfiError::InvalidInput { .. })
    ));

    assert_all_senders_not_connected(&mem_ctrl);
}

#[test]
fn live_loopback_bundle_pairing_persistence_media_input_and_disconnect() {
    let dir = TempDirGuard::new("bundle-loopback");
    let storage_dir = dir.path.to_string_lossy().into_owned();
    let endpoint = make_test_endpoint("tok-live-1");
    let sb = LoopbackSwitchboard::new("tok-live-1");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, mut host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-loop-1",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri, _bundle) = host_handle.create_pairing_session(endpoint).unwrap();

    // 1. Pair using persistent FileCredentialStore
    let listener1 = RecordingListener::new();
    let ctrl1 = SessionController::new_with_connector(
        Arc::new(core_client::FileCredentialStore::new(
            dir.path.join("credentials.postcard"),
        )),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener1.clone())),
    )
    .unwrap();
    let dev_id_1 = ctrl1.device_id().unwrap();
    let paired = ctrl1
        .pair_with_bundle(pair_uri, "Pixel_9_Pro".into())
        .unwrap();
    assert_eq!(paired.room_id, "room-loop-1");
    assert_eq!(ctrl1.list_paired_hosts().unwrap().len(), 1);
    drop(ctrl1);

    // 2. Recreate SessionController from disk storage_dir & verify identity/credential persisted
    let listener_check = RecordingListener::new();
    let ctrl_disk = SessionController::new(
        storage_dir.clone(),
        Box::new(ListenerAdapter(listener_check)),
    )
    .unwrap();
    assert_eq!(ctrl_disk.device_id().unwrap(), dev_id_1);
    assert_eq!(ctrl_disk.list_paired_hosts().unwrap().len(), 1);
    drop(ctrl_disk);

    // 3. Connect with loopback connector using persisted credentials
    let listener2 = RecordingListener::new();
    let ctrl2 = SessionController::new_with_connector(
        Arc::new(core_client::FileCredentialStore::new(
            dir.path.join("credentials.postcard"),
        )),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener2.clone())),
    )
    .unwrap();

    ctrl2.connect("room-loop-1".into()).unwrap();

    assert!(
        listener2.wait_until(Duration::from_secs(5), |ev| {
            ev.states
                .iter()
                .any(|s| matches!(s, FfiSessionState::Connected { .. }))
        }),
        "client did not reach Connected state"
    );
    assert!(matches!(
        ctrl2.state(),
        FfiSessionState::Connected {
            transport: FfiTransportKind::Mock
        }
    ));

    // Wait for host to finish PeerAuthenticated + initial RequestIdr
    rt.block_on(async {
        let mut saw_peer = false;
        let mut saw_idr = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(saw_peer && saw_idr) {
            let ev = tokio::time::timeout_at(deadline, host_events.recv())
                .await
                .expect("timed out waiting for host auth/idr")
                .expect("host event channel closed");
            match ev {
                SessionEvent::PeerAuthenticated { device_id, .. } => {
                    assert_eq!(device_id, dev_id_1);
                    saw_peer = true;
                }
                SessionEvent::IdrRequested { reason } => {
                    assert_eq!(reason, IdrReason::Initial);
                    saw_idr = true;
                }
                _ => {}
            }
        }

        let hs = host_handle.session();
        hs.send_video_config(VideoConfig {
            codec: VideoCodec::H264,
            width: 1280,
            height: 720,
            fps: 60,
            extradata: vec![0, 0, 0, 1, 0x67, 0x42],
            is_dual_atlas: false,
        })
        .await
        .unwrap();
        hs.send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x88, 0x84],
        })
        .await
        .unwrap();
        hs.send_video_frame(VideoFrame {
            is_idr: false,
            data: vec![0, 0, 0, 1, 0x41, 0x9a],
        })
        .await
        .unwrap();
        hs.send_audio_config(AudioConfig {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
        })
        .await
        .unwrap();
        hs.send_audio_frame(AudioFrame {
            data: vec![0xaa, 0xbb, 0xcc],
        })
        .await
        .unwrap();
        hs.send_cursor_state(CursorState {
            visible: true,
            x: 32000,
            y: 16000,
            cursor_hash: 0xdead_beef,
        })
        .await
        .unwrap();
        hs.send_cursor_image(CursorImage {
            cursor_hash: 0xdead_beef,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 16],
        })
        .await
        .unwrap();
        hs.send_clipboard(ClipboardSync {
            seq_hash: 99,
            text: "host clipboard 中文".into(),
        })
        .await
        .unwrap();
    });

    assert!(
        listener2.wait_until(Duration::from_secs(5), |ev| {
            !ev.video_configs.is_empty()
                && ev.video_frames.len() >= 2
                && !ev.audio_configs.is_empty()
                && !ev.audio_frames.is_empty()
                && !ev.cursor_states.is_empty()
                && !ev.cursor_images.is_empty()
                && !ev.clipboards.is_empty()
                && !ev.stats.is_empty()
        }),
        "missing expected downstream callbacks"
    );

    let snap = listener2.snapshot();
    assert_eq!(snap.video_configs[0].codec, FfiVideoCodec::H264);
    assert_eq!(snap.video_configs[0].width, 1280);
    assert!(snap.video_frames[0].is_idr);
    assert!(!snap.video_frames[1].is_idr);
    assert_eq!(snap.audio_configs[0].codec, FfiAudioCodec::Opus);
    assert_eq!(snap.audio_frames[0].data, vec![0xaa, 0xbb, 0xcc]);
    assert_eq!(snap.cursor_states[0].cursor_hash, 0xdead_beef);
    assert_eq!(snap.cursor_images[0].rgba.len(), 16);
    assert_eq!(snap.clipboards[0], (99, "host clipboard 中文".to_string()));
    assert!(snap.errors.is_empty());

    // Connected empty unicode text is a safe no-op; oversized / >10 touch points fail cleanly.
    ctrl2.send_unicode_text(String::new()).unwrap();
    assert!(matches!(
        ctrl2.send_touch_event(vec![
            FfiTouchPoint {
                id: 0,
                phase: FfiTouchPhase::Down,
                x: 1,
                y: 1
            };
            11
        ]),
        Err(FfiError::InvalidInput { .. })
    ));

    // Send input/control upstream to host.
    ctrl2.send_mouse_move_rel(15, -20).unwrap();
    ctrl2.send_mouse_move_abs(40000, 50000).unwrap();
    ctrl2.send_mouse_button(FfiMouseButton::Right, true).unwrap();
    ctrl2.send_mouse_wheel(0, -120).unwrap();
    ctrl2
        .send_touch_event(vec![FfiTouchPoint {
            id: 7,
            phase: FfiTouchPhase::Move,
            x: 1234,
            y: 5678,
        }])
        .unwrap();
    ctrl2.send_key_event(0xE048, 0x26, true, 0x01).unwrap();
    ctrl2.send_unicode_text("中文直接上屏".into()).unwrap();
    ctrl2.send_clipboard(1001, "client clip".into()).unwrap();
    ctrl2
        .send_display_config(FfiDisplayConfig {
            target_width: 2560,
            target_height: 1440,
            fps: 120,
            privacy_screen: true,
            virtual_display: true,
        })
        .unwrap();
    ctrl2
        .send_quality_config(FfiQualityConfig {
            max_bitrate_kbps: 12_000,
            min_bitrate_kbps: 1_000,
            prefer_codec: FfiVideoCodec::Hevc,
        })
        .unwrap();
    ctrl2.send_media_ack(2, 4, 1).unwrap();
    ctrl2.request_idr(FfiIdrReason::DecodeError).unwrap();

    rt.block_on(async {
        let mut got_unicode = false;
        let mut got_display = false;
        let mut got_quality = false;
        let mut got_ack = false;
        let mut got_idr_err = false;
        let mut got_clip = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(got_unicode && got_display && got_quality && got_ack && got_idr_err && got_clip) {
            let ev = tokio::time::timeout_at(deadline, host_events.recv())
                .await
                .expect("timed out waiting for host upstream events")
                .expect("host event channel closed");
            match ev {
                SessionEvent::Input(InputEvent::UnicodeText(u)) => {
                    assert_eq!(u.text, "中文直接上屏");
                    got_unicode = true;
                }
                SessionEvent::Clipboard(c) => {
                    assert_eq!(c.text, "client clip");
                    got_clip = true;
                }
                SessionEvent::DisplayConfig(d) => {
                    assert_eq!(d.target_width, 2560);
                    assert!(d.privacy_screen);
                    got_display = true;
                }
                SessionEvent::QualityConfig(q) => {
                    assert_eq!(q.prefer_codec, VideoCodec::Hevc);
                    got_quality = true;
                }
                SessionEvent::MediaAck(a) => {
                    assert_eq!(a.last_decoded_seq, 2);
                    got_ack = true;
                }
                SessionEvent::IdrRequested {
                    reason: IdrReason::DecodeError,
                } => {
                    got_idr_err = true;
                }
                _ => {}
            }
        }
    });

    // Disconnect and verify post-disconnect behavior + host removal.
    ctrl2.disconnect();
    assert_eq!(ctrl2.state(), FfiSessionState::Disconnected);
    assert_all_senders_not_connected(&ctrl2);

    assert!(ctrl2.remove_paired_host("room-loop-1".into()).unwrap());
    assert!(ctrl2.list_paired_hosts().unwrap().is_empty());
    assert!(matches!(
        ctrl2.connect("room-loop-1".into()),
        Err(FfiError::PairingFailed { .. })
    ));

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn pair_with_code_without_pinned_host_pub_and_reconnect() {
    let endpoint = make_test_endpoint("tok-code-1");
    let sb = LoopbackSwitchboard::new("tok-code-1");
    let host_identity = IdentityKeypair::generate();
    let expected_host_pub = host_identity.public_bytes().to_vec();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-code-1",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    host_handle
        .create_pairing_session_with_code(
            "PAIR9999".into(),
            endpoint.clone(),
            core_client::current_unix_ms(),
        )
        .unwrap();

    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();

    let ffi_cfg: FfiRelayConfig = endpoint.into();
    let paired = ctrl
        .pair_with_code(
            ffi_cfg.clone(),
            "room-code-1".into(),
            "PAIR9999".into(),
            None,
            "AndroidPhone".into(),
        )
        .unwrap();
    assert_eq!(paired.host_id_pub, expected_host_pub);

    ctrl.connect_with_relay_config("room-code-1".into(), ffi_cfg)
        .unwrap();
    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));

    // Reconnect re-establishes session cleanly.
    ctrl.reconnect().unwrap();
    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .filter(|s| matches!(s, FfiSessionState::Connected { .. }))
            .count()
            >= 2
    }));

    ctrl.disconnect();
    assert_eq!(ctrl.state(), FfiSessionState::Disconnected);

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn reentrant_session_listener_does_not_deadlock_or_panic() {
    let endpoint = make_test_endpoint("tok-reentrant");
    let sb = LoopbackSwitchboard::new("tok-reentrant");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-reentrant",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri, _) = host_handle.create_pairing_session(endpoint).unwrap();

    struct ReentrantState {
        controller: Mutex<Option<Arc<SessionController>>>,
        connected_seen: AtomicBool,
        disconnected_seen: AtomicBool,
        cvar: Condvar,
        lock: Mutex<()>,
    }

    struct ReentrantListener(Arc<ReentrantState>);

    impl SessionListener for ReentrantListener {
        fn on_state_changed(&self, state: FfiSessionState) {
            match state {
                FfiSessionState::Connected { .. } => {
                    if let Some(ctrl) = self.0.controller.lock().unwrap().as_ref().cloned() {
                        let _ = ctrl.stats();
                        let _ = ctrl.request_idr(FfiIdrReason::SurfaceRecreated);
                    }
                    self.0.connected_seen.store(true, Ordering::Release);
                    let _g = self.0.lock.lock().unwrap();
                    self.0.cvar.notify_all();
                }
                FfiSessionState::Disconnected
                    if self.0.connected_seen.load(Ordering::Acquire) =>
                {
                    self.0.disconnected_seen.store(true, Ordering::Release);
                    let _g = self.0.lock.lock().unwrap();
                    self.0.cvar.notify_all();
                }
                _ => {}
            }
        }

        fn on_video_config(&self, _config: FfiVideoConfig) {}

        fn on_video_frame(&self, _frame: FfiVideoFrame) {
            if let Some(ctrl) = self.0.controller.lock().unwrap().as_ref().cloned() {
                let _ = ctrl.stats();
                ctrl.disconnect();
            }
        }

        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, _state: FfiCursorState) {}
        fn on_cursor_image(&self, _image: FfiCursorImage) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, _list: core_client_ffi::FfiMonitorList) {}
        fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}
        fn on_stats(&self, _stats: FfiSessionStats) {}
        fn on_error(&self, _error: FfiError) {}
    }

    let rstate = Arc::new(ReentrantState {
        controller: Mutex::new(None),
        connected_seen: AtomicBool::new(false),
        disconnected_seen: AtomicBool::new(false),
        cvar: Condvar::new(),
        lock: Mutex::new(()),
    });

    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ReentrantListener(Arc::clone(&rstate))),
    )
    .unwrap();
    *rstate.controller.lock().unwrap() = Some(Arc::clone(&ctrl));

    ctrl.pair_with_bundle(pair_uri, "ReentrantDevice".into())
        .unwrap();
    ctrl.connect("room-reentrant".into()).unwrap();

    // Wait for connected callback (which calls stats() & request_idr() inside callback).
    {
        let mut g = rstate.lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !rstate.connected_seen.load(Ordering::Acquire) {
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting for Connected");
            let (ng, _) = rstate.cvar.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    // Wait for host side to finish installing active_client (client Connected can race slightly ahead
    // now that re-entrant request_idr() inside on_state_changed is non-blocking).
    rt.block_on(async {
        let mut host_state = host_handle.subscribe_state();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(*host_state.borrow(), core_client::SessionState::Connected { .. }) {
                host_state.changed().await.expect("host state closed");
            }
        })
        .await
        .expect("timed out waiting for host Connected");

        host_handle
            .session()
            .send_video_frame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65],
            })
            .await
            .unwrap();
    });

    {
        let mut g = rstate.lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !rstate.disconnected_seen.load(Ordering::Acquire) {
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting for re-entrant Disconnected");
            let (ng, _) = rstate.cvar.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    assert_eq!(ctrl.state(), FfiSessionState::Disconnected);
    *rstate.controller.lock().unwrap() = None;

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn callback_dispatcher_preserves_critical_events_under_non_idr_backpressure() {
    struct GateListener {
        gate_lock: Mutex<bool>,
        gate_cvar: Condvar,
        started: AtomicBool,
        video_configs: Mutex<Vec<u16>>,
        idr_seqs: Mutex<Vec<u32>>,
        non_idr_seqs: Mutex<Vec<u32>>,
        states: Mutex<Vec<FfiSessionState>>,
        done_cvar: Condvar,
        done_lock: Mutex<()>,
    }

    impl SessionListener for GateListener {
        fn on_state_changed(&self, state: FfiSessionState) {
            let is_disc = state == FfiSessionState::Disconnected;
            self.states.lock().unwrap().push(state);
            if is_disc {
                let _g = self.done_lock.lock().unwrap();
                self.done_cvar.notify_all();
            }
        }

        fn on_video_config(&self, config: FfiVideoConfig) {
            self.video_configs.lock().unwrap().push(config.width);
        }

        fn on_video_frame(&self, frame: FfiVideoFrame) {
            if frame.seq_id == 0 {
                self.started.store(true, Ordering::Release);
                let mut g = self.gate_lock.lock().unwrap();
                while !*g {
                    g = self.gate_cvar.wait(g).unwrap();
                }
            } else if frame.is_idr {
                self.idr_seqs.lock().unwrap().push(frame.seq_id);
            } else {
                self.non_idr_seqs.lock().unwrap().push(frame.seq_id);
            }
        }

        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, _state: FfiCursorState) {}
        fn on_cursor_image(&self, _image: FfiCursorImage) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, _list: core_client_ffi::FfiMonitorList) {}
        fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}
        fn on_stats(&self, _stats: FfiSessionStats) {}
        fn on_error(&self, _error: FfiError) {}
    }

    let listener = Arc::new(GateListener {
        gate_lock: Mutex::new(false),
        gate_cvar: Condvar::new(),
        started: AtomicBool::new(false),
        video_configs: Mutex::new(Vec::new()),
        idr_seqs: Mutex::new(Vec::new()),
        non_idr_seqs: Mutex::new(Vec::new()),
        states: Mutex::new(Vec::new()),
        done_cvar: Condvar::new(),
        done_lock: Mutex::new(()),
    });

    let dispatcher = CallbackDispatcher::spawn(listener.clone()).unwrap();

    // Block callback thread on frame 0
    dispatcher.push(CallbackItem::VideoFrame(FfiVideoFrame {
        seq_id: 0,
        timestamp_us: 0,
        is_idr: true,
        data: vec![1],
    }));

    let spin_start = Instant::now();
    while !listener.started.load(Ordering::Acquire) {
        assert!(spin_start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(2));
    }

    // Push 200 non-IDR frames (> MAX_NON_IDR_VIDEO_QUEUE = 180) + critical VideoConfig + IDR frame + StateChanged
    for seq in 1..=200u32 {
        dispatcher.push(CallbackItem::VideoFrame(FfiVideoFrame {
            seq_id: seq,
            timestamp_us: seq as u64,
            is_idr: false,
            data: vec![2],
        }));
    }
    dispatcher.push(CallbackItem::VideoConfig(FfiVideoConfig {
        codec: FfiVideoCodec::H264,
        width: 1920,
        height: 1080,
        fps: 60,
        extradata: vec![],
    }));
    dispatcher.push(CallbackItem::VideoFrame(FfiVideoFrame {
        seq_id: 999,
        timestamp_us: 999,
        is_idr: true,
        data: vec![3],
    }));
    dispatcher.push(CallbackItem::StateChanged(FfiSessionState::Disconnected));

    // Unblock callback thread
    {
        let mut g = listener.gate_lock.lock().unwrap();
        *g = true;
        listener.gate_cvar.notify_all();
    }

    {
        let mut g = listener.done_lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !listener
            .states
            .lock()
            .unwrap()
            .contains(&FfiSessionState::Disconnected)
        {
            let now = Instant::now();
            assert!(now < deadline);
            let (ng, _) = listener.done_cvar.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    let non_idr = listener.non_idr_seqs.lock().unwrap();
    assert_eq!(
        *non_idr,
        vec![200],
        "overflow past MAX_NON_IDR_VIDEO_QUEUE (180) must flush atomically into one latest-seq discontinuity sentinel"
    );
    assert_eq!(*listener.video_configs.lock().unwrap(), vec![1920]);
    assert_eq!(*listener.idr_seqs.lock().unwrap(), vec![999]);
}

// ============================================================================
// Regression Tests for M5 Iteration 2 Remediation
// ============================================================================

fn b64url_decode_no_pad(input: &str) -> Vec<u8> {
    fn val(b: u8) -> u8 {
        match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => panic!("invalid base64url byte {b}"),
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let rem = bytes.len() - i;
        let b0 = val(bytes[i]) as u32;
        let b1 = val(bytes[i + 1]) as u32;
        if rem == 2 {
            out.push(((b0 << 2) | (b1 >> 4)) as u8);
            break;
        }
        let b2 = val(bytes[i + 2]) as u32;
        if rem == 3 {
            let n = (b0 << 10) | (b1 << 4) | (b2 >> 2);
            out.push((n >> 8) as u8);
            out.push((n & 0xff) as u8);
            break;
        }
        let b3 = val(bytes[i + 3]) as u32;
        let n = (b0 << 18) | (b1 << 12) | (b2 << 6) | b3;
        out.push((n >> 16) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    out
}

fn b64url_encode_no_pad(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() { data[i + 1] as u32 } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if i + 1 < data.len() {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if i + 2 < data.len() {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
        i += 3;
    }
    out
}

#[test]
fn concurrent_disconnect_and_connect_do_not_clobber_state_or_emit_spurious_disconnected() {
    let endpoint = make_test_endpoint("tok-race-dc");
    let sb = LoopbackSwitchboard::new("tok-race-dc");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-race",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri, _) = host_handle.create_pairing_session(endpoint).unwrap();
    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();
    ctrl.pair_with_bundle(pair_uri, "RaceDevice".into()).unwrap();

    // Case 1: disconnect() (with slow transport close) races with connect() 30ms later.
    ctrl.connect("room-race".into()).unwrap();
    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));

    sb.close_delay_ms.store(220, Ordering::Release);
    let ctrl_disc = Arc::clone(&ctrl);
    let t_disc = std::thread::spawn(move || {
        ctrl_disc.disconnect();
    });

    std::thread::sleep(Duration::from_millis(30));
    listener.inner.lock().unwrap().states.clear();
    sb.close_delay_ms.store(0, Ordering::Release);
    ctrl.connect("room-race".into()).unwrap();

    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));
    t_disc.join().unwrap();
    std::thread::sleep(Duration::from_millis(60));

    assert!(
        matches!(
            ctrl.state(),
            FfiSessionState::Connected {
                transport: FfiTransportKind::Mock
            }
        ),
        "expected Connected state, got {:?}",
        ctrl.state()
    );
    let states_after_reconnect = listener.snapshot().states;
    assert!(
        !states_after_reconnect.contains(&FfiSessionState::Disconnected),
        "stale disconnect() emitted spurious Disconnected: {states_after_reconnect:?}"
    );

    // Case 2: connect() (with slow close of old session) superseded by disconnect() 30ms later.
    sb.close_delay_ms.store(220, Ordering::Release);
    let ctrl_conn = Arc::clone(&ctrl);
    let t_conn = std::thread::spawn(move || ctrl_conn.connect("room-race".into()));
    std::thread::sleep(Duration::from_millis(30));
    sb.close_delay_ms.store(0, Ordering::Release);
    ctrl.disconnect();

    let conn_res = t_conn.join().unwrap();
    assert!(
        conn_res.is_err(),
        "superseded connect() must return structured Err instead of clobbering disconnect"
    );
    assert_eq!(ctrl.state(), FfiSessionState::Disconnected);

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn concurrent_pair_and_connect_do_not_clobber_state_or_emit_spurious_disconnected() {
    let endpoint = make_test_endpoint("tok-race-pair");
    let sb = LoopbackSwitchboard::new("tok-race-pair");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-pair-race",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri_1, _) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();
    ctrl.pair_with_bundle(pair_uri_1, "PairRaceInitial".into())
        .unwrap();

    // Case 1: pair_with_bundle() races with connect() 30ms later.
    let (pair_uri_2, _) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    listener.inner.lock().unwrap().states.clear();
    sb.connect_delay_ms.store(200, Ordering::Release);

    let ctrl_pair = Arc::clone(&ctrl);
    let t_pair =
        std::thread::spawn(move || ctrl_pair.pair_with_bundle(pair_uri_2, "PairRace2".into()));

    std::thread::sleep(Duration::from_millis(30));
    sb.connect_delay_ms.store(0, Ordering::Release);
    ctrl.connect("room-pair-race".into()).unwrap();

    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));
    let _ = t_pair.join().unwrap();
    std::thread::sleep(Duration::from_millis(60));

    assert!(
        matches!(
            ctrl.state(),
            FfiSessionState::Connected {
                transport: FfiTransportKind::Mock
            }
        ),
        "expected Connected state, got {:?}",
        ctrl.state()
    );
    let states = listener.snapshot().states;
    let conn_idx = states
        .iter()
        .position(|s| matches!(s, FfiSessionState::Connecting))
        .expect("missing Connecting state");
    assert!(
        !states[conn_idx..].contains(&FfiSessionState::Disconnected),
        "pair_with_bundle emitted Disconnected after connect started: {states:?}"
    );

    ctrl.disconnect();
    assert_eq!(ctrl.state(), FfiSessionState::Disconnected);

    // Case 2: pair_with_code() races with connect() 30ms later.
    host_handle
        .create_pairing_session_with_code(
            "RACE2026".into(),
            endpoint.clone(),
            core_client::current_unix_ms(),
        )
        .unwrap();
    listener.inner.lock().unwrap().states.clear();
    sb.connect_delay_ms.store(200, Ordering::Release);

    let ctrl_pair_code = Arc::clone(&ctrl);
    let ffi_cfg: FfiRelayConfig = endpoint.into();
    let t_pair_code = std::thread::spawn(move || {
        ctrl_pair_code.pair_with_code(
            ffi_cfg,
            "room-pair-race".into(),
            "RACE2026".into(),
            None,
            "PairCodeRace".into(),
        )
    });

    std::thread::sleep(Duration::from_millis(30));
    sb.connect_delay_ms.store(0, Ordering::Release);
    ctrl.connect("room-pair-race".into()).unwrap();

    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));
    let _ = t_pair_code.join().unwrap();
    std::thread::sleep(Duration::from_millis(60));

    assert!(matches!(
        ctrl.state(),
        FfiSessionState::Connected {
            transport: FfiTransportKind::Mock
        }
    ));
    let states2 = listener.snapshot().states;
    let conn_idx2 = states2
        .iter()
        .position(|s| matches!(s, FfiSessionState::Connecting))
        .expect("missing Connecting state");
    assert!(
        !states2[conn_idx2..].contains(&FfiSessionState::Disconnected),
        "pair_with_code emitted Disconnected after connect started: {states2:?}"
    );

    ctrl.disconnect();
    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn uri_parsing_maps_truncated_utf8_and_malformed_urls_to_invalid_uri_and_rejects_whitespace_room()
{
    let endpoint = make_test_endpoint("tok-uri-check");
    let valid_cfg_uri = endpoint.to_uri().unwrap();
    let raw_cfg = b64url_decode_no_pad(valid_cfg_uri.strip_prefix("rp-cfg://v1/").unwrap());
    for len in 0..raw_cfg.len() {
        let trunc_uri = format!("rp-cfg://v1/{}", b64url_encode_no_pad(&raw_cfg[..len]));
        assert!(
            matches!(parse_relay_config(trunc_uri), Err(FfiError::InvalidUri { .. })),
            "truncated rp-cfg at len={len} must map to InvalidUri"
        );
    }

    let bundle = PairingBundle {
        room_id: "room-uri-1".into(),
        pairing_code: "ABCD1234".into(),
        host_id_pub: [0x11; 32],
        relay_config: endpoint.clone(),
    };
    let valid_pair_uri = bundle.to_uri().unwrap();
    let raw_pair = b64url_decode_no_pad(valid_pair_uri.strip_prefix("rp-pair://v1/").unwrap());
    for len in 0..raw_pair.len() {
        let trunc_uri = format!("rp-pair://v1/{}", b64url_encode_no_pad(&raw_pair[..len]));
        assert!(
            matches!(
                parse_pairing_bundle(trunc_uri),
                Err(FfiError::InvalidUri { .. })
            ),
            "truncated rp-pair at len={len} must map to InvalidUri"
        );
    }

    // Invalid UTF-8 inside Postcard string payloads must map to InvalidUri (not Protocol).
    let marker_cfg = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443/v1/XXXXXXXX".into(),
        quic_addr: Some("127.0.0.1:8444".into()),
        relay_token: "tok-utf8".into(),
        tls_sha256: None,
        allow_insecure_local: false,
        noise_pub: None,
    };
    let mut bad_utf8_cfg =
        b64url_decode_no_pad(marker_cfg.to_uri().unwrap().strip_prefix("rp-cfg://v1/").unwrap());
    let pos = bad_utf8_cfg
        .windows(8)
        .position(|w| w == b"XXXXXXXX")
        .expect("marker present");
    bad_utf8_cfg[pos..pos + 8].copy_from_slice(&[0xff, 0xfe, 0xfd, 0xfc, 0xfa, 0xf9, 0xf8, 0xf7]);
    let bad_utf8_cfg_uri = format!("rp-cfg://v1/{}", b64url_encode_no_pad(&bad_utf8_cfg));
    assert!(matches!(
        parse_relay_config(bad_utf8_cfg_uri),
        Err(FfiError::InvalidUri { .. })
    ));

    let marker_bundle = PairingBundle {
        room_id: "room-XXXXXXXX".into(),
        pairing_code: "ABCD1234".into(),
        host_id_pub: [0x22; 32],
        relay_config: endpoint.clone(),
    };
    let mut bad_utf8_pair = b64url_decode_no_pad(
        marker_bundle
            .to_uri()
            .unwrap()
            .strip_prefix("rp-pair://v1/")
            .unwrap(),
    );
    let pos_p = bad_utf8_pair
        .windows(8)
        .position(|w| w == b"XXXXXXXX")
        .expect("bundle marker present");
    bad_utf8_pair[pos_p..pos_p + 8]
        .copy_from_slice(&[0xff, 0xfe, 0xfd, 0xfc, 0xfa, 0xf9, 0xf8, 0xf7]);
    let bad_utf8_pair_uri = format!("rp-pair://v1/{}", b64url_encode_no_pad(&bad_utf8_pair));
    assert!(matches!(
        parse_pairing_bundle(bad_utf8_pair_uri),
        Err(FfiError::InvalidUri { .. })
    ));

    // Valid standard wss URLs must continue to parse cleanly.
    for good_wss in [
        "wss://127.0.0.1:8443/v1/connect",
        "wss://10.0.2.2:8443/v1/connect",
        "wss://relay.example.com/v1/connect",
        "wss://[::1]:8443/v1/connect",
    ] {
        let ok_cfg = RelayEndpointConfig {
            wss_url: good_wss.into(),
            quic_addr: Some("10.0.2.2:8444".into()),
            relay_token: "tok-good".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        };
        let uri = ok_cfg.to_uri().unwrap();
        let parsed = parse_relay_config(uri).expect(good_wss);
        assert_eq!(parsed.wss_url, good_wss);
    }

    // Malformed wss_url, malformed quic_addr, and empty relay_token (when !allow_insecure_local)
    // must be rejected as InvalidUri.
    let bad_configs = [
        RelayEndpointConfig {
            wss_url: "wss://not a valid url!!!".into(),
            quic_addr: Some("127.0.0.1:8444".into()),
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://bad!host:8443/v1/connect".into(),
            quic_addr: None,
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:0/v1/connect".into(),
            quic_addr: None,
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("not-an-addr".into()),
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("relay.example.com:0".into()),
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some(":8444".into()),
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("bad!host:8444".into()),
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("127.0.0.1:8444".into()),
            relay_token: "   ".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
    ];
    for bad in bad_configs {
        let uri = bad.to_uri().unwrap();
        assert!(
            matches!(parse_relay_config(uri), Err(FfiError::InvalidUri { .. })),
            "expected InvalidUri for {bad:?}"
        );
    }

    // pair_with_code must reject whitespace-only room_id and device_name with InvalidInput.
    let listener = RecordingListener::new();
    let ctrl = SessionController::new_in_memory(Box::new(ListenerAdapter(listener)));
    let ffi_cfg: FfiRelayConfig = endpoint.into();
    assert!(matches!(
        ctrl.pair_with_code(
            ffi_cfg.clone(),
            "   ".into(),
            "ABCD1234".into(),
            None,
            "Pixel".into(),
        ),
        Err(FfiError::InvalidInput { .. })
    ));
    assert!(matches!(
        ctrl.pair_with_code(
            ffi_cfg,
            "room-1".into(),
            "ABCD1234".into(),
            None,
            "   ".into(),
        ),
        Err(FfiError::InvalidInput { .. })
    ));
}

#[test]
fn callback_dispatcher_coalesces_cursor_state_while_preserving_cursor_image() {
    struct CursorGateListener {
        gate_lock: Mutex<bool>,
        gate_cvar: Condvar,
        started: AtomicBool,
        cursor_states: Mutex<Vec<FfiCursorState>>,
        cursor_images: Mutex<Vec<FfiCursorImage>>,
        states: Mutex<Vec<FfiSessionState>>,
        done_cvar: Condvar,
        done_lock: Mutex<()>,
    }

    impl SessionListener for CursorGateListener {
        fn on_state_changed(&self, state: FfiSessionState) {
            let is_disc = state == FfiSessionState::Disconnected;
            self.states.lock().unwrap().push(state);
            if is_disc {
                let _g = self.done_lock.lock().unwrap();
                self.done_cvar.notify_all();
            }
        }
        fn on_video_config(&self, _config: FfiVideoConfig) {}
        fn on_video_frame(&self, frame: FfiVideoFrame) {
            if frame.seq_id == 0 {
                self.started.store(true, Ordering::Release);
                let mut g = self.gate_lock.lock().unwrap();
                while !*g {
                    g = self.gate_cvar.wait(g).unwrap();
                }
            }
        }
        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, state: FfiCursorState) {
            self.cursor_states.lock().unwrap().push(state);
        }
        fn on_cursor_image(&self, image: FfiCursorImage) {
            self.cursor_images.lock().unwrap().push(image);
        }
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, _list: core_client_ffi::FfiMonitorList) {}
        fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}
        fn on_stats(&self, _stats: FfiSessionStats) {}
        fn on_error(&self, _error: FfiError) {}
    }

    let listener = Arc::new(CursorGateListener {
        gate_lock: Mutex::new(false),
        gate_cvar: Condvar::new(),
        started: AtomicBool::new(false),
        cursor_states: Mutex::new(Vec::new()),
        cursor_images: Mutex::new(Vec::new()),
        states: Mutex::new(Vec::new()),
        done_cvar: Condvar::new(),
        done_lock: Mutex::new(()),
    });

    let dispatcher = CallbackDispatcher::spawn(listener.clone()).unwrap();
    dispatcher.push(CallbackItem::VideoFrame(FfiVideoFrame {
        seq_id: 0,
        timestamp_us: 0,
        is_idr: true,
        data: vec![1],
    }));

    let spin_start = Instant::now();
    while !listener.started.load(Ordering::Acquire) {
        assert!(spin_start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(2));
    }

    for i in 0..500u16 {
        dispatcher.push(CallbackItem::CursorState(FfiCursorState {
            visible: true,
            x: i,
            y: i * 2,
            cursor_hash: 1000 + i as u64,
        }));
    }
    for i in 0..10u64 {
        dispatcher.push(CallbackItem::CursorImage(FfiCursorImage {
            cursor_hash: 5000 + i,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255, 255, 255, 255],
        }));
    }
    dispatcher.push(CallbackItem::StateChanged(FfiSessionState::Disconnected));

    {
        let mut g = listener.gate_lock.lock().unwrap();
        *g = true;
        listener.gate_cvar.notify_all();
    }

    {
        let mut g = listener.done_lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !listener
            .states
            .lock()
            .unwrap()
            .contains(&FfiSessionState::Disconnected)
        {
            let now = Instant::now();
            assert!(now < deadline);
            let (ng, _) = listener.done_cvar.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
    }

    let cs = listener.cursor_states.lock().unwrap();
    assert_eq!(cs.len(), 1, "expected 500 CursorStates coalesced to 1");
    assert_eq!(cs[0].x, 499);
    assert_eq!(cs[0].y, 998);
    assert_eq!(cs[0].cursor_hash, 1499);
    assert_eq!(listener.cursor_images.lock().unwrap().len(), 10);
}

#[test]
fn triple_slash_empty_authority_urls_rejected_as_invalid_uri() {
    let cases = [
        ("wss:///v1/connect", false),
        ("wss:///", false),
        ("wss://\\v1/connect", false),
        ("ws:///v1/connect", true),
        ("ws:///", true),
    ];
    for (wss_url, allow_insecure_local) in cases {
        let cfg = RelayEndpointConfig {
            wss_url: wss_url.into(),
            quic_addr: None,
            relay_token: "tok-triple".into(),
            tls_sha256: None,
            allow_insecure_local,
            noise_pub: None,
        };
        let cfg_uri = cfg.to_uri().unwrap();
        assert!(
            matches!(parse_relay_config(cfg_uri), Err(FfiError::InvalidUri { .. })),
            "parse_relay_config must reject triple-slash url '{wss_url}' as InvalidUri"
        );

        let bundle = PairingBundle {
            room_id: "room-triple".into(),
            pairing_code: "ABCD1234".into(),
            host_id_pub: [0x33; 32],
            relay_config: cfg,
        };
        let bundle_uri = bundle.to_uri().unwrap();
        assert!(
            matches!(
                parse_pairing_bundle(bundle_uri.clone()),
                Err(FfiError::InvalidUri { .. })
            ),
            "parse_pairing_bundle must reject triple-slash url '{wss_url}' as InvalidUri"
        );

        let sb = LoopbackSwitchboard::new("tok-triple");
        let listener = RecordingListener::new();
        let ctrl = SessionController::new_with_connector(
            Arc::new(InMemoryCredentialStore::new()),
            sb.connector(),
            fast_session_config(),
            Box::new(ListenerAdapter(listener)),
        )
        .unwrap();
        assert!(
            matches!(
                ctrl.pair_with_bundle(bundle_uri, "Pixel".into()),
                Err(FfiError::InvalidUri { .. })
            ),
            "pair_with_bundle must reject triple-slash url '{wss_url}' as InvalidUri"
        );
        assert_eq!(sb.connect_calls.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn direct_ffi_relay_config_rejects_malformed_endpoints_without_dialing_or_overwriting_credentials()
{
    let endpoint = make_test_endpoint("tok-direct-cfg");
    let sb = LoopbackSwitchboard::new("tok-direct-cfg");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-direct-cfg",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri, _) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();
    ctrl.pair_with_bundle(pair_uri, "DirectCfgPhone".into())
        .unwrap();

    let calls_before = sb.connect_calls.load(Ordering::Relaxed);
    let original_hosts = ctrl.list_paired_hosts().unwrap();
    assert_eq!(original_hosts.len(), 1);
    assert_eq!(original_hosts[0].relay_config.wss_url, endpoint.wss_url);
    assert_eq!(original_hosts[0].relay_config.quic_addr, endpoint.quic_addr);

    let malformed_configs = [
        FfiRelayConfig {
            wss_url: "wss://127.0.0.1:0/v1/connect".into(),
            quic_addr: None,
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("not-an-addr".into()),
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("127.0.0.1:0".into()),
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "wss:///v1/connect".into(),
            quic_addr: None,
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "ws:///v1/connect".into(),
            quic_addr: None,
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: true,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "http://127.0.0.1:8443/v1/connect".into(),
            quic_addr: None,
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "wss://bad!host:8443/v1/connect".into(),
            quic_addr: None,
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect\n".into(),
            quic_addr: None,
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("127.0.0.1:8444 ".into()),
            relay_token: "tok-direct-cfg".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        },
        FfiRelayConfig {
            wss_url: "ws://127.0.0.1:8443/v1/connect".into(),
            quic_addr: None,
            relay_token: "".into(),
            tls_sha256: None,
            allow_insecure_local: true,
            noise_pub: None,
        },
    ];

    for bad in malformed_configs {
        assert!(
            matches!(
                ctrl.pair_with_code(
                    bad.clone(),
                    "room-direct-cfg".into(),
                    "ABCD1234".into(),
                    None,
                    "DirectCfgPhone".into(),
                ),
                Err(FfiError::InvalidInput { .. })
            ),
            "pair_with_code must reject {bad:?} with InvalidInput"
        );
        assert!(
            matches!(
                ctrl.connect_with_relay_config("room-direct-cfg".into(), bad.clone()),
                Err(FfiError::InvalidInput { .. })
            ),
            "connect_with_relay_config must reject {bad:?} with InvalidInput"
        );
    }

    // Zero transport dials were triggered and stored credential was NOT overwritten.
    assert_eq!(sb.connect_calls.load(Ordering::Relaxed), calls_before);
    assert_eq!(ctrl.list_paired_hosts().unwrap(), original_hosts);

    // Enabling allow_insecure_local allows local ws:// with empty token on direct FfiRelayConfig,
    // while ws:///v1/connect remains rejected with InvalidInput.
    ctrl.set_allow_insecure_local(true);
    assert!(matches!(
        ctrl.connect_with_relay_config(
            "room-direct-cfg".into(),
            FfiRelayConfig {
                wss_url: "ws:///v1/connect".into(),
                quic_addr: None,
                relay_token: "".into(),
                tls_sha256: None,
                allow_insecure_local: true,
                noise_pub: None,
            },
        ),
        Err(FfiError::InvalidInput { .. })
    ));

    let sb_empty = LoopbackSwitchboard::new("");
    let listener_local = RecordingListener::new();
    let ctrl_local = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb_empty.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener_local.clone())),
    )
    .unwrap();
    ctrl_local.set_allow_insecure_local(true);
    let local_endpoint = RelayEndpointConfig {
        wss_url: "ws://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let host_identity2 = IdentityKeypair::generate();
    let (host_handle2, _ev2, host_task2) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-local-ws",
            host_identity2,
            Arc::new(InMemoryTrustStoreRepo::new()),
            sb_empty.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };
    let (local_pair_uri2, _) = host_handle2
        .create_pairing_session(local_endpoint.clone())
        .unwrap();
    ctrl_local
        .pair_with_bundle(local_pair_uri2, "LocalDev".into())
        .unwrap();
    ctrl_local
        .connect_with_relay_config("room-local-ws".into(), local_endpoint.into())
        .unwrap();
    assert!(listener_local.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));
    ctrl_local.disconnect();

    rt.block_on(async {
        sb.close_acceptor();
        sb_empty.close_acceptor();
        host_handle.shutdown().await;
        host_handle2.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task2).await;
    });
}

#[test]
fn concurrent_connect_failure_during_pairing_resets_state_from_pairing_to_disconnected() {
    let sb = LoopbackSwitchboard::new("");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-pair-fail",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let empty_tok_ep = RelayEndpointConfig {
        wss_url: "ws://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let (pair_uri_1, _) = host_handle
        .create_pairing_session(empty_tok_ep.clone())
        .unwrap();

    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();
    ctrl.set_allow_insecure_local(true);
    ctrl.pair_with_bundle(pair_uri_1, "SeedPhone".into())
        .unwrap();

    // Disable allow_empty_token_for_test so connect("room-pair-fail") fails inside
    // ClientSession::connect() while a second pair_with_bundle() holds state == Pairing.
    ctrl.set_allow_insecure_local(false);
    let (pair_uri_2, _) = host_handle.create_pairing_session(empty_tok_ep).unwrap();
    listener.inner.lock().unwrap().states.clear();
    sb.connect_delay_ms.store(220, Ordering::Release);

    let ctrl_pair = Arc::clone(&ctrl);
    let t_pair = std::thread::spawn(move || ctrl_pair.pair_with_bundle(pair_uri_2, "Phone2".into()));

    assert!(
        listener.wait_until(Duration::from_secs(2), |ev| {
            ev.states.contains(&FfiSessionState::Pairing)
        }),
        "expected Pairing state before concurrent connect"
    );
    assert_eq!(ctrl.state(), FfiSessionState::Pairing);

    sb.connect_delay_ms.store(0, Ordering::Release);
    let conn_err = ctrl.connect("room-pair-fail".into());
    assert!(
        matches!(conn_err, Err(FfiError::InvalidInput { .. })),
        "expected InvalidInput when empty-token credential connects with allow_insecure_local=false, got {conn_err:?}"
    );
    assert_eq!(
        ctrl.state(),
        FfiSessionState::Disconnected,
        "state must reset from Pairing to Disconnected when concurrent connect fails"
    );

    let _ = t_pair.join().unwrap();
    assert!(listener.wait_until(Duration::from_secs(2), |ev| {
        ev.states.contains(&FfiSessionState::Disconnected)
    }));
    assert_eq!(ctrl.state(), FfiSessionState::Disconnected);

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn oversized_relay_token_on_direct_ffi_relay_config_rejected_as_invalid_input() {
    let endpoint = make_test_endpoint("tok-oversize-seed");
    let sb = LoopbackSwitchboard::new("tok-oversize-seed");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-oversize-tok",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri, _) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener)),
    )
    .unwrap();
    ctrl.pair_with_bundle(pair_uri, "OversizePhone".into())
        .unwrap();

    let calls_before = sb.connect_calls.load(Ordering::Relaxed);
    let original_hosts = ctrl.list_paired_hosts().unwrap();
    assert_eq!(original_hosts.len(), 1);

    for len in [513usize, 600usize] {
        let bad_cfg = FfiRelayConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("127.0.0.1:8444".into()),
            relay_token: "a".repeat(len),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        };
        let pair_res = ctrl.pair_with_code(
            bad_cfg.clone(),
            "room-oversize-tok".into(),
            "ABCD1234".into(),
            None,
            "OversizePhone".into(),
        );
        assert!(
            matches!(pair_res, Err(FfiError::InvalidInput { .. })),
            "pair_with_code with {len}-byte relay_token must return InvalidInput, got {pair_res:?}"
        );

        let conn_res = ctrl.connect_with_relay_config("room-oversize-tok".into(), bad_cfg);
        assert!(
            matches!(conn_res, Err(FfiError::InvalidInput { .. })),
            "connect_with_relay_config with {len}-byte relay_token must return InvalidInput, got {conn_res:?}"
        );
    }

    assert_eq!(sb.connect_calls.load(Ordering::Relaxed), calls_before);
    assert_eq!(ctrl.list_paired_hosts().unwrap(), original_hosts);

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn concurrent_failing_connect_during_shutdown_resets_connected_state_to_disconnected() {
    let sb_ok = LoopbackSwitchboard::new("tok-race-ok");
    let sb_empty = LoopbackSwitchboard::new("");
    let rt = bridge::runtime().unwrap();

    let (host_ok, _ev_ok, host_task_ok) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-race-ok",
            IdentityKeypair::generate(),
            Arc::new(InMemoryTrustStoreRepo::new()),
            sb_ok.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };
    let (host_empty, _ev_empty, host_task_empty) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-race-empty",
            IdentityKeypair::generate(),
            Arc::new(InMemoryTrustStoreRepo::new()),
            sb_empty.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let ep_ok = make_test_endpoint("tok-race-ok");
    let ep_empty = RelayEndpointConfig {
        wss_url: "ws://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };

    let (pair_ok_uri, _) = host_ok.create_pairing_session(ep_ok).unwrap();
    let (pair_empty_uri, _) = host_empty.create_pairing_session(ep_empty).unwrap();

    // Seed both credentials into a shared store: "room-race-empty" uses allow_insecure_local=true
    // during pairing, then the main controller keeps allow_insecure_local=false so connecting to
    // "room-race-empty" fails synchronously inside ClientSession::connect().
    let shared_store = Arc::new(InMemoryCredentialStore::new());
    let seeder = SessionController::new_with_connector(
        Arc::clone(&shared_store) as Arc<dyn core_client::CredentialStore>,
        sb_empty.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(RecordingListener::new())),
    )
    .unwrap();
    seeder.set_allow_insecure_local(true);
    seeder
        .pair_with_bundle(pair_empty_uri, "RacePhone".into())
        .unwrap();

    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        shared_store,
        sb_ok.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();
    ctrl.pair_with_bundle(pair_ok_uri, "RacePhone".into())
        .unwrap();

    ctrl.connect("room-race-ok".into()).unwrap();
    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states.iter().any(|s| {
            matches!(
                s,
                FfiSessionState::Connected {
                    transport: FfiTransportKind::Mock
                }
            )
        })
    }));
    assert_eq!(
        ctrl.state(),
        FfiSessionState::Connected {
            transport: FfiTransportKind::Mock
        }
    );

    listener.inner.lock().unwrap().states.clear();
    sb_ok.close_delay_ms.store(250, Ordering::Release);

    let ctrl_t1 = Arc::clone(&ctrl);
    let t1 = std::thread::spawn(move || ctrl_t1.connect("room-race-ok".into()));

    std::thread::sleep(Duration::from_millis(30));

    // Thread 2 calls connect() with had_prev == false while Thread 1 is blocked in
    // shutdown_active_session and last_state is still Connected.
    let r2 = ctrl.connect("room-race-empty".into());
    assert!(
        matches!(r2, Err(FfiError::InvalidInput { .. })),
        "expected InvalidInput for empty relay_token, got {r2:?}"
    );
    assert_eq!(
        ctrl.state(),
        FfiSessionState::Disconnected,
        "state must not remain zombie Connected after concurrent failing connect"
    );

    let r1 = t1.join().unwrap();
    assert!(
        matches!(r1, Err(FfiError::Transport { .. })),
        "expected superseded Transport error on t1, got {r1:?}"
    );

    assert_eq!(ctrl.state(), FfiSessionState::Disconnected);
    assert!(matches!(
        ctrl.send_mouse_move_rel(1, 1),
        Err(FfiError::NotConnected)
    ));
    assert!(
        listener.wait_until(Duration::from_secs(2), |ev| {
            ev.states.contains(&FfiSessionState::Disconnected)
        }),
        "expected StateChanged(Disconnected) to be emitted, observed {:?}",
        listener.snapshot().states
    );

    rt.block_on(async {
        sb_ok.close_acceptor();
        sb_empty.close_acceptor();
        host_ok.shutdown().await;
        host_empty.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task_ok).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task_empty).await;
    });
}

#[test]
fn execute_pair_with_code_retries_transient_errors_and_fails_immediately_on_fatal() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex as StdMutex;
    use core_client_ffi::pairing::execute_pair_with_code;
    use core_transport::{Transport, TransportConnectConfig, TransportConnector, TransportError};

    struct FlakyCodeConnector {
        inner: Arc<dyn TransportConnector>,
        calls: AtomicUsize,
        seen_conn_ids: StdMutex<Vec<u64>>,
        mode: FlakyMode,
    }

    #[derive(Clone, Copy)]
    enum FlakyMode {
        TransientRecover,
        ClosedRecover,
        ClosedExhaust,
        Normal,
    }

    #[async_trait::async_trait]
    impl TransportConnector for FlakyCodeConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_conn_ids.lock().unwrap().push(config.conn_id);
            match self.mode {
                FlakyMode::TransientRecover => {
                    if idx == 0 {
                        return Err(TransportError::PeerDisconnected {
                            reason: "transient pre-pair drop".into(),
                        });
                    }
                    if idx == 1 {
                        return Err(TransportError::WebSocket("transient ws reset".into()));
                    }
                }
                FlakyMode::ClosedRecover => {
                    if idx < 2 {
                        return Err(TransportError::Closed);
                    }
                }
                FlakyMode::ClosedExhaust => {
                    return Err(TransportError::Closed);
                }
                FlakyMode::Normal => {}
            }
            self.inner.connect_control(config).await
        }
    }

    let endpoint = make_test_endpoint("tok-code-retry");
    let ffi_cfg: FfiRelayConfig = endpoint.clone().into();
    let sb = LoopbackSwitchboard::new("tok-code-retry");
    let host_identity = IdentityKeypair::generate();
    let host_pub = host_identity.public_bytes().to_vec();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-code-retry",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let cred_store = InMemoryCredentialStore::new();

    // 1. Transient PeerDisconnected + WebSocket reset recover on attempt 3 with fresh non-zero conn_ids.
    let (_uri1, b1) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let conn_transient = Arc::new(FlakyCodeConnector {
        inner: sb.connector(),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        mode: FlakyMode::TransientRecover,
    });
    let cred1 = rt
        .block_on(execute_pair_with_code(
            ffi_cfg.clone(),
            "room-code-retry".into(),
            b1.pairing_code,
            Some(host_pub.clone()),
            "CodeRetryPhone".into(),
            conn_transient.clone(),
            &cred_store,
            &fast_session_config(),
        ))
        .expect("transient errors should recover within 3 attempts");
    assert_eq!(cred1.room_id, "room-code-retry");
    assert_eq!(conn_transient.calls.load(Ordering::SeqCst), 3);
    let cids1 = conn_transient.seen_conn_ids.lock().unwrap().clone();
    assert_eq!(cids1.len(), 3);
    assert!(cids1.iter().all(|&cid| cid != 0));
    assert_ne!(cids1[0], cids1[1]);
    assert_ne!(cids1[1], cids1[2]);
    assert_ne!(cids1[0], cids1[2]);

    // 2. TransportError::Closed (FfiError::NotConnected) retries up to 3 attempts and recovers/exhausts.
    let (_uri2, b2) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let conn_closed_ok = Arc::new(FlakyCodeConnector {
        inner: sb.connector(),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        mode: FlakyMode::ClosedRecover,
    });
    let cred2 = rt
        .block_on(execute_pair_with_code(
            ffi_cfg.clone(),
            "room-code-retry".into(),
            b2.pairing_code.clone(),
            Some(host_pub.clone()),
            "CodeClosedRecover".into(),
            conn_closed_ok.clone(),
            &cred_store,
            &fast_session_config(),
        ))
        .expect("Closed should recover on attempt 3");
    assert_eq!(cred2.room_id, "room-code-retry");
    assert_eq!(conn_closed_ok.calls.load(Ordering::SeqCst), 3);

    let (_uri3, b3) = host_handle.create_pairing_session(endpoint).unwrap();
    let conn_closed_fail = Arc::new(FlakyCodeConnector {
        inner: sb.connector(),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        mode: FlakyMode::ClosedExhaust,
    });
    let err_closed = rt
        .block_on(execute_pair_with_code(
            ffi_cfg.clone(),
            "room-code-retry".into(),
            b3.pairing_code.clone(),
            Some(host_pub.clone()),
            "CodeClosedExhaust".into(),
            conn_closed_fail.clone(),
            &cred_store,
            &fast_session_config(),
        ))
        .unwrap_err();
    assert!(matches!(err_closed, FfiError::NotConnected));
    assert_eq!(conn_closed_fail.calls.load(Ordering::SeqCst), 3);

    // 3. Fatal errors fail immediately in 0 or 1 attempt with no retry backoff.
    let mut bad_cfg = ffi_cfg.clone();
    bad_cfg.relay_token = String::new();
    let conn_invalid = Arc::new(FlakyCodeConnector {
        inner: sb.connector(),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        mode: FlakyMode::Normal,
    });
    let err_invalid = rt
        .block_on(execute_pair_with_code(
            bad_cfg,
            "room-code-retry".into(),
            b3.pairing_code.clone(),
            Some(host_pub.clone()),
            "FatalCfg".into(),
            conn_invalid.clone(),
            &cred_store,
            &fast_session_config(),
        ))
        .unwrap_err();
    assert!(matches!(err_invalid, FfiError::InvalidInput { .. }));
    assert_eq!(conn_invalid.calls.load(Ordering::SeqCst), 0);

    let mut wrong_tok_cfg = ffi_cfg.clone();
    wrong_tok_cfg.relay_token = "wrong-token".into();
    let conn_auth = Arc::new(FlakyCodeConnector {
        inner: sb.connector(),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        mode: FlakyMode::Normal,
    });
    let err_auth = rt
        .block_on(execute_pair_with_code(
            wrong_tok_cfg,
            "room-code-retry".into(),
            b3.pairing_code,
            Some(host_pub.clone()),
            "FatalAuth".into(),
            conn_auth.clone(),
            &cred_store,
            &fast_session_config(),
        ))
        .unwrap_err();
    assert!(matches!(err_auth, FfiError::RelayAuthRejected { .. }));
    assert_eq!(conn_auth.calls.load(Ordering::SeqCst), 1);

    let conn_wrong_code = Arc::new(FlakyCodeConnector {
        inner: sb.connector(),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        mode: FlakyMode::Normal,
    });
    let err_code = rt
        .block_on(execute_pair_with_code(
            ffi_cfg,
            "room-code-retry".into(),
            "WRONG999".into(),
            Some(host_pub),
            "FatalCode".into(),
            conn_wrong_code.clone(),
            &cred_store,
            &fast_session_config(),
        ))
        .unwrap_err();
    assert!(matches!(err_code, FfiError::PairingFailed { .. }));
    assert_eq!(conn_wrong_code.calls.load(Ordering::SeqCst), 1);

    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn callback_dispatcher_purges_stale_generation_and_caps_idr_queue() {
    struct GatedListener {
        gate: (Mutex<bool>, Condvar),
        entered: (Mutex<bool>, Condvar),
        frames: Mutex<Vec<u32>>,
        configs: Mutex<Vec<u16>>,
    }

    impl SessionListener for GatedListener {
        fn on_state_changed(&self, _state: FfiSessionState) {
            {
                let mut e = self.entered.0.lock().unwrap();
                *e = true;
                self.entered.1.notify_all();
            }
            let mut g = self.gate.0.lock().unwrap();
            while !*g {
                g = self.gate.1.wait(g).unwrap();
            }
        }
        fn on_video_config(&self, config: FfiVideoConfig) {
            self.configs.lock().unwrap().push(config.width);
        }
        fn on_video_frame(&self, frame: FfiVideoFrame) {
            self.frames.lock().unwrap().push(frame.seq_id);
        }
        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, _state: FfiCursorState) {}
        fn on_cursor_image(&self, _image: FfiCursorImage) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, _list: core_client_ffi::FfiMonitorList) {}
        fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}
        fn on_stats(&self, _stats: FfiSessionStats) {}
        fn on_error(&self, _error: FfiError) {}
    }

    let listener = Arc::new(GatedListener {
        gate: (Mutex::new(false), Condvar::new()),
        entered: (Mutex::new(false), Condvar::new()),
        frames: Mutex::new(Vec::new()),
        configs: Mutex::new(Vec::new()),
    });
    let dispatcher = CallbackDispatcher::spawn(listener.clone()).unwrap();

    // Park the callback thread inside on_state_changed so queued items accumulate deterministically.
    dispatcher.push_for_gen(1, CallbackItem::StateChanged(FfiSessionState::Connecting));
    {
        let mut e = listener.entered.0.lock().unwrap();
        while !*e {
            e = listener.entered.1.wait(e).unwrap();
        }
    }

    // Enqueue stale generation-1 VideoConfig and IDR frames.
    dispatcher.push_for_gen(
        1,
        CallbackItem::VideoConfig(FfiVideoConfig {
            codec: FfiVideoCodec::H264,
            width: 111,
            height: 111,
            fps: 30,
            extradata: vec![1, 2, 3],
        }),
    );
    dispatcher.push_for_gen(
        1,
        CallbackItem::VideoFrame(FfiVideoFrame {
            seq_id: 999,
            timestamp_us: 0,
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65],
        }),
    );

    // Purge all generation < 2 callbacks and reject any late generation-1 push.
    dispatcher.purge_before_gen(2);
    dispatcher.push_for_gen(
        1,
        CallbackItem::VideoFrame(FfiVideoFrame {
            seq_id: 1000,
            timestamp_us: 0,
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65],
        }),
    );

    // Push generation-2 VideoConfig + 25 IDRs -> IDR queue MUST cap to latest 16!
    dispatcher.push_for_gen(
        2,
        CallbackItem::VideoConfig(FfiVideoConfig {
            codec: FfiVideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            extradata: vec![4, 5, 6],
        }),
    );
    for seq in 1..=25u32 {
        dispatcher.push_for_gen(
            2,
            CallbackItem::VideoFrame(FfiVideoFrame {
                seq_id: seq,
                timestamp_us: seq as u64,
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65],
            }),
        );
    }

    {
        let mut g = listener.gate.0.lock().unwrap();
        *g = true;
        listener.gate.1.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while listener.frames.lock().unwrap().len() < 16 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for capped 16 gen-2 IDR frames before dispatcher drop"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(dispatcher);

    let configs = listener.configs.lock().unwrap().clone();
    assert_eq!(configs, vec![1920], "stale gen-1 VideoConfig must be purged");
    let frames = listener.frames.lock().unwrap().clone();
    assert_eq!(frames.len(), 16, "IDR queue must cap at MAX_IDR_VIDEO_QUEUE=16");
    assert_eq!(frames, (10..=25u32).collect::<Vec<_>>());
}

#[test]
fn controller_monitor_list_switch_and_clear_route_cache_roundtrip() {
    use core_proto::{MonitorInfo, MonitorList};

    let endpoint = make_test_endpoint("tok-mon-ffi");
    let sb = LoopbackSwitchboard::new("tok-mon-ffi");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, mut host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-mon-ffi",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let (pair_uri, _) = host_handle.create_pairing_session(endpoint).unwrap();
    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(listener.clone())),
    )
    .unwrap();
    ctrl.clear_route_cache();
    assert!(ctrl.monitor_list().monitors.is_empty());
    assert_eq!(ctrl.monitor_list().active_index, 0);

    ctrl.pair_with_bundle(pair_uri, "MonPhone".into()).unwrap();
    ctrl.connect("room-mon-ffi".into()).unwrap();

    // Host automatically receives MonitorsRequested after connect.
    let got_req = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = host_events.recv().await {
                if matches!(ev, SessionEvent::MonitorsRequested) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    });
    assert!(got_req, "expected automatic MonitorsRequested on connect");

    let sample_list = MonitorList {
        monitors: vec![
            MonitorInfo {
                index: 0,
                name: "显示器 1".into(),
                left: 0,
                top: 0,
                width: 2560,
                height: 1600,
                is_primary: true,
            },
            MonitorInfo {
                index: 1,
                name: "副屏 2".into(),
                left: -1920,
                top: 0,
                width: 1920,
                height: 1080,
                is_primary: false,
            },
        ],
        active_index: 0,
    };
    rt.block_on(host_handle.session().send_monitor_list(sample_list))
        .unwrap();

    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.monitor_lists.iter().any(|l| l.monitors.len() == 2)
    }));
    let cached = ctrl.monitor_list();
    assert_eq!(cached.active_index, 0);
    assert_eq!(cached.monitors.len(), 2);
    assert_eq!(cached.monitors[1].left, -1920);
    assert_eq!(cached.monitors[1].name, "副屏 2");

    // Client requests switch_monitor(1) -> Host receives SwitchMonitor { monitor_index: 1 }.
    ctrl.switch_monitor(1).unwrap();
    let switched_idx = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = host_events.recv().await {
                if let SessionEvent::SwitchMonitor(sw) = ev {
                    return Some(sw.monitor_index);
                }
            }
            None
        })
        .await
        .unwrap_or(None)
    });
    assert_eq!(switched_idx, Some(1));

    ctrl.request_monitor_list().unwrap();
    let got_req_2 = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = host_events.recv().await {
                if matches!(ev, SessionEvent::MonitorsRequested) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    });
    assert!(got_req_2);

    ctrl.disconnect();
    assert!(ctrl.monitor_list().monitors.is_empty());
    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });
}

#[test]
fn med04_connect_online_host_emits_no_spurious_disconnected_and_stale_purge_preserves_idr_gate() {
    // Part 1: connect_online_host with fresh VPS-Key enrollment transitions Pairing -> Connecting -> Connected
    // WITHOUT emitting a spurious Disconnected between Pairing and Connecting!
    let endpoint = make_test_endpoint("tok-med04-ffi");
    let sb = LoopbackSwitchboard::new("tok-med04-ffi");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let mut host_cfg = fast_session_config();
    host_cfg.allow_vps_key_auto_enroll = true;
    host_cfg.vps_enroll_relay_token = Some("tok-med04-ffi".into());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-med04-ffi",
            host_identity.clone(),
            host_trust_repo,
            sb.acceptor(),
            host_cfg,
        )
        .unwrap()
    };

    let listener = RecordingListener::new();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        fast_session_config(),
        Box::new(ListenerAdapter(Arc::clone(&listener))),
    )
    .unwrap();

    let ffi_relay = FfiRelayConfig::from(endpoint);
    let host_pub_hex = hex::encode(host_identity.public_bytes());
    let paired = ctrl
        .connect_online_host(
            ffi_relay,
            "room-med04-ffi".into(),
            host_pub_hex,
            "Pixel-MED04".into(),
            false,
        )
        .expect("connect_online_host must enroll and connect cleanly");
    assert_eq!(paired.room_id, "room-med04-ffi");

    assert!(listener.wait_until(Duration::from_secs(5), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));

    let snap = listener.snapshot();
    let pair_idx = snap
        .states
        .iter()
        .position(|s| matches!(s, FfiSessionState::Pairing))
        .expect("must observe Pairing state during fresh connect_online_host");
    let conn_idx = snap
        .states
        .iter()
        .position(|s| matches!(s, FfiSessionState::Connected { .. }))
        .expect("must observe Connected state");
    assert!(pair_idx < conn_idx);
    assert!(
        !snap.states[pair_idx..conn_idx]
            .iter()
            .any(|s| matches!(s, FfiSessionState::Disconnected)),
        "connect_online_host MUST NOT emit a spurious Disconnected flash between Pairing and Connected; states={:?}",
        snap.states
    );

    ctrl.disconnect();
    rt.block_on(async {
        sb.close_acceptor();
        host_handle.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    });

    // Part 2: Stale purge_before_gen(old) does NOT reset awaiting_idr_after_drop, and stale gen StateChanged is dropped!
    let rec2 = RecordingListener::new();
    let disp = CallbackDispatcher::spawn(Arc::new(ListenerAdapter(Arc::clone(&rec2)))).unwrap();
    disp.purge_before_gen(5);
    // Enter awaiting_idr_after_drop via upstream discontinuity:
    disp.push_video_discontinuity(5, 100);
    // Stale purge_before_gen(4) MUST NOT clear awaiting_idr_after_drop!
    disp.purge_before_gen(4);
    // Push a non-IDR P-frame on gen 5 -> must remain suppressed (replaced by discontinuity sentinel, not real data)
    disp.push_for_gen(
        5,
        CallbackItem::VideoFrame(FfiVideoFrame {
            seq_id: 101,
            timestamp_us: 101,
            is_idr: false,
            data: vec![0, 0, 0, 1, 0x41],
        }),
    );
    // Stale gen 4 StateChanged(Disconnected) MUST be dropped while gen 5 Connected is delivered!
    disp.push_for_gen(4, CallbackItem::StateChanged(FfiSessionState::Disconnected));
    disp.push_for_gen(
        5,
        CallbackItem::StateChanged(FfiSessionState::Connected {
            transport: FfiTransportKind::Wss,
        }),
    );
    assert!(rec2.wait_until(Duration::from_secs(2), |ev| {
        ev.states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Connected { .. }))
    }));
    let snap2 = rec2.snapshot();
    assert!(
        !snap2
            .states
            .iter()
            .any(|s| matches!(s, FfiSessionState::Disconnected)),
        "stale gen-4 StateChanged(Disconnected) must be dropped"
    );
    assert!(
        !snap2
            .video_frames
            .iter()
            .any(|f| !f.is_idr && !f.data.is_empty()),
        "stale purge_before_gen(4) must NOT clear awaiting_idr_after_drop and leak headless P-frames"
    );
    drop(disp);
}

#[test]
fn med08_dispatcher_close_and_clear_skips_tokio_join_and_isolates_callback_panics() {
    use core_client_ffi::FfiMonitorList;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // Part 1: Panicking SessionListener callback is caught by catch_unwind; rp-ffi-cb stays alive!
    struct PanickingListener {
        panicked_once: AtomicBool,
        frames_ok: Arc<Mutex<Vec<u32>>>,
        states: Arc<Mutex<Vec<FfiSessionState>>>,
        cvar: Arc<(Mutex<usize>, Condvar)>,
    }
    impl SessionListener for PanickingListener {
        fn on_state_changed(&self, state: FfiSessionState) {
            self.states.lock().unwrap().push(state);
            let mut n = self.cvar.0.lock().unwrap();
            *n += 1;
            self.cvar.1.notify_all();
        }
        fn on_video_config(&self, _config: FfiVideoConfig) {}
        fn on_video_frame(&self, frame: FfiVideoFrame) {
            if frame.seq_id == 1 && !self.panicked_once.swap(true, Ordering::SeqCst) {
                panic!("simulated JNI listener panic");
            }
            self.frames_ok.lock().unwrap().push(frame.seq_id);
            let mut n = self.cvar.0.lock().unwrap();
            *n += 1;
            self.cvar.1.notify_all();
        }
        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, _state: FfiCursorState) {}
        fn on_cursor_image(&self, _image: FfiCursorImage) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, _list: FfiMonitorList) {}
        fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}
        fn on_stats(&self, _stats: FfiSessionStats) {}
        fn on_error(&self, _error: FfiError) {}
    }

    let frames_ok = Arc::new(Mutex::new(Vec::new()));
    let states = Arc::new(Mutex::new(Vec::new()));
    let cvar = Arc::new((Mutex::new(0usize), Condvar::new()));
    let disp_panic = CallbackDispatcher::spawn(Arc::new(PanickingListener {
        panicked_once: AtomicBool::new(false),
        frames_ok: Arc::clone(&frames_ok),
        states: Arc::clone(&states),
        cvar: Arc::clone(&cvar),
    }))
    .unwrap();
    disp_panic.push_for_gen(
        1,
        CallbackItem::VideoFrame(FfiVideoFrame {
            seq_id: 1,
            timestamp_us: 1,
            is_idr: true,
            data: vec![1],
        }),
    );
    disp_panic.push_for_gen(
        1,
        CallbackItem::VideoFrame(FfiVideoFrame {
            seq_id: 2,
            timestamp_us: 2,
            is_idr: true,
            data: vec![2],
        }),
    );
    disp_panic.push_for_gen(1, CallbackItem::StateChanged(FfiSessionState::Connecting));
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut g = cvar.0.lock().unwrap();
        while *g < 2 {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "rp-ffi-cb thread died after listener panic");
            let (ng, _) = cvar.1.wait_timeout(g, rem).unwrap();
            g = ng;
        }
    }
    assert_eq!(*frames_ok.lock().unwrap(), vec![2]);
    assert_eq!(*states.lock().unwrap(), vec![FfiSessionState::Connecting]);
    drop(disp_panic);

    // Part 2 & 3: close_and_clear() discards pending queued callbacks, AND dropping
    // CallbackDispatcher from a Tokio worker thread returns immediately without blocking on join()!
    struct BlockingListener {
        entered: Arc<(Mutex<bool>, Condvar)>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        delivered_frames: Arc<AtomicUsize>,
    }
    impl SessionListener for BlockingListener {
        fn on_state_changed(&self, _state: FfiSessionState) {
            {
                let mut e = self.entered.0.lock().unwrap();
                *e = true;
                self.entered.1.notify_all();
            }
            let mut g = self.gate.0.lock().unwrap();
            while !*g {
                g = self.gate.1.wait(g).unwrap();
            }
        }
        fn on_video_config(&self, _config: FfiVideoConfig) {}
        fn on_video_frame(&self, _frame: FfiVideoFrame) {
            self.delivered_frames.fetch_add(1, Ordering::SeqCst);
        }
        fn on_audio_config(&self, _config: FfiAudioConfig) {}
        fn on_audio_frame(&self, _frame: FfiAudioFrame) {}
        fn on_cursor_state(&self, _state: FfiCursorState) {}
        fn on_cursor_image(&self, _image: FfiCursorImage) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_monitor_list(&self, _list: FfiMonitorList) {}
        fn on_host_lock_state(&self, _state: core_client_ffi::FfiHostLockState) {}
        fn on_stats(&self, _stats: FfiSessionStats) {}
        fn on_error(&self, _error: FfiError) {}
    }

    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let delivered_frames = Arc::new(AtomicUsize::new(0));
    let disp_block = CallbackDispatcher::spawn(Arc::new(BlockingListener {
        entered: Arc::clone(&entered),
        gate: Arc::clone(&gate),
        delivered_frames: Arc::clone(&delivered_frames),
    }))
    .unwrap();

    // Block rp-ffi-cb inside on_state_changed, then queue 20 video frames.
    disp_block.push_for_gen(1, CallbackItem::StateChanged(FfiSessionState::Connecting));
    {
        let mut e = entered.0.lock().unwrap();
        while !*e {
            e = entered.1.wait(e).unwrap();
        }
    }
    for seq in 1..=20u32 {
        disp_block.push_for_gen(
            1,
            CallbackItem::VideoFrame(FfiVideoFrame {
                seq_id: seq,
                timestamp_us: seq as u64,
                is_idr: true,
                data: vec![0, 0, 0, 1],
            }),
        );
    }

    // Drop disp_block INSIDE a Tokio worker thread while rp-ffi-cb is still blocked on `gate`!
    let rt = bridge::runtime().unwrap();
    let drop_elapsed = rt.block_on(async move {
        tokio::time::timeout(
            Duration::from_millis(500),
            tokio::spawn(async move {
                let t0 = Instant::now();
                drop(disp_block);
                t0.elapsed()
            }),
        )
        .await
        .expect("dropping CallbackDispatcher on a Tokio worker MUST NOT block waiting for rp-ffi-cb join()")
        .unwrap()
    });
    assert!(
        drop_elapsed < Duration::from_millis(200),
        "Tokio worker drop took too long: {drop_elapsed:?}"
    );

    // Unblock rp-ffi-cb and give it a brief moment -> ZERO of the 20 queued frames may be delivered!
    {
        let mut g = gate.0.lock().unwrap();
        *g = true;
        gate.1.notify_all();
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        delivered_frames.load(Ordering::SeqCst),
        0,
        "close_and_clear() on Drop must discard all pending queued callbacks"
    );
}

#[test]
fn ffi_geo_policy_conversions_and_validation() {
    let status = core_client::RelayGeoPolicyStatus {
        configured: core_client::GeoPolicyMode::Auto,
        effective: core_client::GeoPolicyMode::BlockCn,
        vps_region: core_client::VpsRegion::Overseas,
        blocked_count: 17,
        cn_v4_ranges: 4117,
        cn_v6_ranges: 2014,
    };
    let ffi: FfiRelayGeoPolicyStatus = status.into();
    assert_eq!(ffi.configured, FfiGeoPolicyMode::Auto);
    assert_eq!(ffi.effective, FfiGeoPolicyMode::BlockCn);
    assert_eq!(ffi.vps_region, FfiVpsRegion::Overseas);
    assert_eq!(ffi.blocked_count, 17);
    assert_eq!(ffi.cn_v4_ranges, 4117);
    assert_eq!(ffi.cn_v6_ranges, 2014);

    assert_eq!(
        core_client::GeoPolicyMode::from(FfiGeoPolicyMode::BlockNonCn),
        core_client::GeoPolicyMode::BlockNonCn
    );
    assert_eq!(
        core_client::GeoPolicyMode::from(FfiGeoPolicyMode::AllowAll),
        core_client::GeoPolicyMode::AllowAll
    );

    let ctrl = SessionController::new_in_memory(Box::new(ListenerAdapter(RecordingListener::new())));
    let bad_cfg = FfiRelayConfig {
        wss_url: "wss:///v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: false,
        noise_pub: None,
    };
    assert!(matches!(
        ctrl.fetch_relay_geo_policy(bad_cfg.clone()),
        Err(FfiError::InvalidInput { .. })
    ));
    assert!(matches!(
        ctrl.set_relay_geo_policy(bad_cfg, FfiGeoPolicyMode::AllowAll),
        Err(FfiError::InvalidInput { .. })
    ));
}

#[test]
fn ffi_p2p_controls_and_direct_path_stats_roundtrip() {
    use core_client::DirectPathKind;
    use core_client_ffi::{FfiDirectPathKind, FfiSessionStats};

    for (raw_kind, expected_ffi) in [
        (DirectPathKind::None, FfiDirectPathKind::None),
        (DirectPathKind::LanDirect, FfiDirectPathKind::LanDirect),
        (DirectPathKind::P2pIpv6, FfiDirectPathKind::P2pIpv6),
        (DirectPathKind::P2pIpv4, FfiDirectPathKind::P2pIpv4),
    ] {
        let raw = core_client::SessionStats {
            direct_path: raw_kind,
            direct_control_active: raw_kind != DirectPathKind::None,
            ..Default::default()
        };
        let ffi = FfiSessionStats::from_raw(&raw, 4000, 60.0);
        assert_eq!(ffi.direct_path, expected_ffi);
        assert_eq!(ffi.direct_control_active, raw_kind != DirectPathKind::None);
    }

    let endpoint = make_test_endpoint("tok-p2p-ffi");
    let sb = LoopbackSwitchboard::new("tok-p2p-ffi");
    let host_identity = IdentityKeypair::generate();
    let host_trust_repo = Arc::new(InMemoryTrustStoreRepo::new());

    let rt = bridge::runtime().unwrap();
    let (host_handle, _host_events, host_task) = {
        let _g = rt.enter();
        HostSessionManager::start(
            "room-p2p-ffi",
            host_identity,
            host_trust_repo,
            sb.acceptor(),
            fast_session_config(),
        )
        .unwrap()
    };

    let in_mem =
        SessionController::new_in_memory(Box::new(ListenerAdapter(RecordingListener::new())));
    assert!(in_mem.p2p_enabled());

    let mut cfg = fast_session_config();
    cfg.enable_lan_probe = true;
    cfg.stun_servers.clear();

    let (pair_uri, _) = host_handle.create_pairing_session(endpoint).unwrap();
    let ctrl = SessionController::new_with_connector(
        Arc::new(InMemoryCredentialStore::new()),
        sb.connector(),
        cfg,
        Box::new(ListenerAdapter(RecordingListener::new())),
    )
    .unwrap();

    assert!(ctrl.p2p_enabled());
    ctrl.set_p2p_enabled(false);
    assert!(!ctrl.p2p_enabled());

    ctrl.pair_with_bundle(pair_uri, "P2pPhone".into()).unwrap();
    ctrl.connect("room-p2p-ffi".into()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !matches!(ctrl.state(), FfiSessionState::Connected { .. }) {
        assert!(Instant::now() < deadline, "timed out waiting for FFI connect");
        std::thread::sleep(Duration::from_millis(20));
    }

    ctrl.notify_network_changed();
    ctrl.set_p2p_enabled(true);
    assert!(ctrl.p2p_enabled());
    ctrl.notify_network_changed();
    assert_eq!(ctrl.stats().direct_path, FfiDirectPathKind::None);

    ctrl.disconnect();
    rt.block_on(async {
        host_handle.shutdown().await;
        let _ = host_task.await;
    });
}

#[test]
fn android_host_controller_announces_platform_android_and_streams_over_noise_udp() {
    use core_client_ffi::{AndroidHostController, FfiFecMode, FfiSystemAction, HostEventListener};
    use relay_server::cli::{run_init, start_relay_server, InitArgs};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    struct HostRecorder {
        touches: Mutex<Vec<Vec<FfiTouchPoint>>>,
        keys: Mutex<Vec<u16>>,
        actions: Mutex<Vec<FfiSystemAction>>,
    }
    impl HostEventListener for HostRecorder {
        fn on_host_state_changed(
            &self,
            _running: bool,
            _connected_client: Option<String>,
            _status_text: String,
        ) {
        }
        fn on_input_touch(&self, points: Vec<FfiTouchPoint>) {
            self.touches.lock().unwrap().push(points);
        }
        fn on_input_mouse_abs(&self, _x: u16, _y: u16) {}
        fn on_input_mouse_button(&self, _button: FfiMouseButton, _pressed: bool) {}
        fn on_input_mouse_wheel(&self, _dx: i16, _dy: i16) {}
        fn on_input_key(&self, _scancode: u16, vk: u16, pressed: bool, _modifiers: u8) {
            if pressed {
                self.keys.lock().unwrap().push(vk);
            }
        }
        fn on_input_unicode(&self, _text: String) {}
        fn on_clipboard(&self, _seq_hash: u64, _text: String) {}
        fn on_request_idr(&self, _reason: FfiIdrReason) {}
        fn on_display_config(&self, _config: FfiDisplayConfig) {}
        fn on_quality_config(&self, _config: FfiQualityConfig) {}
        fn on_session_mode(&self, _config: core_client_ffi::types::FfiSessionModeConfig) {}
        fn on_system_action(&self, action: FfiSystemAction) {
            self.actions.lock().unwrap().push(action);
        }
        fn on_preview_watch_changed(&self, _active: bool, _max_bytes: u32, _quality: String) {}
    }

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("relay.toml");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (relay, ep) = rt.block_on(async {
        let mut cfg = run_init(&InitArgs {
            out: cfg_path.clone(),
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
            admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            public_host: Some("127.0.0.1".into()),
            san: vec![],
            allow_insecure_local: false,
            force: true,
            udp_only: true,
        })
        .unwrap();
        cfg.geo_policy = relay_server::geo::GeoPolicyMode::AllowAll;
        let running = start_relay_server(cfg.clone(), Some(cfg_path))
            .await
            .unwrap();
        let key_uri = cfg.to_key_uri().unwrap();
        let ep = core_proto::RelayEndpointConfig::from_key_and_addr(
            &key_uri,
            &format!("127.0.0.1:{}", running.quic_addr.port()),
        )
        .unwrap();
        (running, ep)
    });

    let recorder = Arc::new(HostRecorder {
        touches: Mutex::new(Vec::new()),
        keys: Mutex::new(Vec::new()),
        actions: Mutex::new(Vec::new()),
    });
    let rec_clone = Arc::clone(&recorder);
    struct HostRecAdapter(Arc<HostRecorder>);
    impl HostEventListener for HostRecAdapter {
        fn on_host_state_changed(&self, r: bool, c: Option<String>, t: String) {
            self.0.on_host_state_changed(r, c, t);
        }
        fn on_input_touch(&self, p: Vec<FfiTouchPoint>) {
            self.0.on_input_touch(p);
        }
        fn on_input_mouse_abs(&self, x: u16, y: u16) {
            self.0.on_input_mouse_abs(x, y);
        }
        fn on_input_mouse_button(&self, b: FfiMouseButton, p: bool) {
            self.0.on_input_mouse_button(b, p);
        }
        fn on_input_mouse_wheel(&self, dx: i16, dy: i16) {
            self.0.on_input_mouse_wheel(dx, dy);
        }
        fn on_input_key(&self, s: u16, v: u16, p: bool, m: u8) {
            self.0.on_input_key(s, v, p, m);
        }
        fn on_input_unicode(&self, t: String) {
            self.0.on_input_unicode(t);
        }
        fn on_clipboard(&self, s: u64, t: String) {
            self.0.on_clipboard(s, t);
        }
        fn on_request_idr(&self, r: FfiIdrReason) {
            self.0.on_request_idr(r);
        }
        fn on_display_config(&self, c: FfiDisplayConfig) {
            self.0.on_display_config(c);
        }
        fn on_quality_config(&self, c: FfiQualityConfig) {
            self.0.on_quality_config(c);
        }
        fn on_session_mode(&self, c: core_client_ffi::types::FfiSessionModeConfig) {
            self.0.on_session_mode(c);
        }
        fn on_system_action(&self, a: FfiSystemAction) {
            self.0.on_system_action(a);
        }
        fn on_preview_watch_changed(&self, a: bool, m: u32, q: String) {
            self.0.on_preview_watch_changed(a, m, q);
        }
    }

    let host_ctrl = AndroidHostController::new(
        tmp.path().join("host").to_string_lossy().into_owned(),
        Box::new(HostRecAdapter(rec_clone)),
    )
    .unwrap();
    let ffi_ep = FfiRelayConfig::from(ep);
    host_ctrl
        .start(
            ffi_ep.clone(),
            "Hotspot-Phone".into(),
            1080,
            2400,
            60,
            FfiFecMode::Auto,
            false,
        )
        .unwrap();
    assert!(host_ctrl.is_running());
    assert!(host_ctrl.room_id().starts_with("mob-"));

    let client_listener = RecordingListener::new();
    let client_ctrl = SessionController::new(
        tmp.path().join("client").to_string_lossy().into_owned(),
        Box::new(ListenerAdapter(client_listener.clone())),
    )
    .unwrap();

    // 1. Discover host over Noise-UDP 0-RTT directory and assert platform == "android".
    let deadline = Instant::now() + Duration::from_secs(5);
    let discovered = loop {
        let list = client_ctrl.discover_online_hosts(ffi_ep.clone()).unwrap();
        if let Some(h) = list.into_iter().find(|h| h.room_id == host_ctrl.room_id()) {
            break h;
        }
        assert!(Instant::now() < deadline, "timed out waiting for Android host announcement");
        std::thread::sleep(Duration::from_millis(80));
    };
    assert_eq!(discovered.platform, "android");
    assert_eq!(discovered.host_name, "Hotspot-Phone");

    // 2. Connect via VPS-key auto-enrollment over Noise-UDP 0-RTT.
    client_ctrl
        .connect_online_host(
            ffi_ep,
            discovered.room_id,
            discovered.host_id_pub_hex,
            "Controller-Phone".into(),
            false,
        )
        .unwrap();
    let c_deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(client_ctrl.state(), FfiSessionState::Connected { .. }) {
        assert!(Instant::now() < c_deadline, "client failed to connect: {:?}", client_ctrl.state());
        std::thread::sleep(Duration::from_millis(40));
    }
    std::thread::sleep(Duration::from_millis(120));

    // 3. Stream VideoConfig + IDR VideoFrame from AndroidHostController -> Client SessionListener.
    host_ctrl
        .send_video_config(FfiVideoCodec::H264, 720, 1600, 60, vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x28])
        .unwrap();
    host_ctrl
        .send_video_frame(1_000, true, vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB])
        .unwrap();
    let got_frame = client_listener.wait_until(Duration::from_secs(3), |ev| !ev.video_frames.is_empty());
    assert!(got_frame, "client never received video frame from AndroidHostController");
    assert!(client_listener.inner.lock().unwrap().video_frames[0].is_idr);

    // 4. Send Touch, Key (Back = 0xA6), and SystemAction::LockScreen -> HostEventListener.
    client_ctrl
        .send_touch_event(vec![FfiTouchPoint {
            id: 1,
            phase: core_client_ffi::FfiTouchPhase::Down,
            x: 32768,
            y: 32768,
        }])
        .unwrap();
    client_ctrl.send_key_event(0, 0xA6, true, 0).unwrap();
    client_ctrl
        .send_system_action(FfiSystemAction::LockScreen)
        .unwrap();

    let i_deadline = Instant::now() + Duration::from_secs(3);
    while recorder.touches.lock().unwrap().is_empty()
        || recorder.keys.lock().unwrap().is_empty()
        || !recorder
            .actions
            .lock()
            .unwrap()
            .iter()
            .any(|a| matches!(a, FfiSystemAction::LockScreen))
    {
        assert!(
            Instant::now() < i_deadline,
            "host did not receive all input/system actions (actions={:?})",
            *recorder.actions.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(recorder.keys.lock().unwrap()[0], 0xA6);
    assert!(recorder
        .actions
        .lock()
        .unwrap()
        .iter()
        .any(|a| matches!(a, FfiSystemAction::LockScreen)));

    client_ctrl.disconnect();
    host_ctrl.stop();
    assert!(!host_ctrl.is_running());
    rt.block_on(async {
        let _ = relay.shutdown_tx.send(true);
        let _ = relay.join_handle.await;
    });
}
