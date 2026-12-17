use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use core_proto::frame::MAX_LAN_ADDRS;
use core_proto::{
    decode_cleartext_for, decrypt_record, encrypt_record, AudioConfig, AudioFrame, AuthRejectCode,
    Channel, ClientCapabilities, ClipboardSync, CursorImage, CursorState, Direction,
    DisplayConfig, EnvelopeKind, Frame, FramePayload, IdrReason, KeyEvent, LanCandidates, MediaAck,
    MonitorList, MouseButtonEvent, MouseMoveAbs, MouseMoveRel, MouseWheel, NonceCounter,
    QualityConfig, RelayReply, RelayStatus, ReplayGuard, RequestIdr, RequestMonitors, SessionKeys,
    SwitchMonitor, SystemAction, TouchEvent, TrustedDevice, UnicodeText, VideoConfig, VideoFrame,
    HostLockState,
};
use core_transport::{SendMetrics, Transport, TransportKind, TransportMessage, TransportMode};

use crate::error::ClientError;

/// Per-session directional AEAD cipher state (`Mode B` ChaCha20-Poly1305)
/// enforcing monotonic nonces and strict `expected_channel() == Some(channel)` guards.
pub struct AeadSession {
    keys: SessionKeys,
    local_dir: Direction,
    ctrl_tx_nonce: NonceCounter,
    ctrl_rx_guard: ReplayGuard,
    media_tx_nonce: NonceCounter,
    media_rx_guard: ReplayGuard,
    session_epoch: Instant,
    next_ctrl_seq: AtomicU32,
    next_media_seq: AtomicU32,
}

impl AeadSession {
    /// Constructs an `AeadSession` for `local_dir` (`ClientToHost` on Client, `HostToClient` on Host).
    pub fn new(keys: SessionKeys, local_dir: Direction) -> Self {
        Self {
            keys,
            local_dir,
            ctrl_tx_nonce: NonceCounter::new(),
            ctrl_rx_guard: ReplayGuard::with_sliding_window(),
            media_tx_nonce: NonceCounter::new(),
            media_rx_guard: ReplayGuard::new(),
            session_epoch: Instant::now(),
            next_ctrl_seq: AtomicU32::new(1),
            next_media_seq: AtomicU32::new(1),
        }
    }

    pub fn keys(&self) -> &SessionKeys {
        &self.keys
    }

    pub fn local_dir(&self) -> Direction {
        self.local_dir
    }

    pub fn media_last_seen_nonce(&self) -> Option<u64> {
        self.media_rx_guard.last_seen_nonce()
    }

    pub fn control_last_seen_nonce(&self) -> Option<u64> {
        self.ctrl_rx_guard.last_seen_nonce()
    }

    pub fn next_timestamp_us(&self) -> u64 {
        self.session_epoch.elapsed().as_micros() as u64
    }

    pub fn next_seq(&self, channel: Channel) -> u32 {
        match channel {
            Channel::Control => self.next_ctrl_seq.fetch_add(1, Ordering::Relaxed),
            Channel::Media => self.next_media_seq.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Builds a `Frame` for `payload`, validates its channel matches `channel`, and AEAD-encrypts it.
    pub fn build_and_encrypt(
        &mut self,
        channel: Channel,
        payload: FramePayload,
    ) -> Result<Vec<u8>, ClientError> {
        let ft = payload.frame_type();
        if ft.expected_channel() != Some(channel) {
            return Err(ClientError::ChannelMismatch {
                frame_type: ft,
                expected: ft.expected_channel(),
                actual: channel,
            });
        }
        let frame = Frame::new(self.next_seq(channel), self.next_timestamp_us(), payload)?;
        match channel {
            Channel::Control => self.encrypt_control(&frame),
            Channel::Media => self.encrypt_media(&frame),
        }
    }

    /// AEAD-encrypts a `Channel::Control` frame (`Mode B`).
    pub fn encrypt_control(&mut self, frame: &Frame) -> Result<Vec<u8>, ClientError> {
        let key = self.keys.key_for(Channel::Control, self.local_dir);
        Ok(encrypt_record(
            key,
            Channel::Control,
            self.local_dir,
            &mut self.ctrl_tx_nonce,
            frame,
        )?)
    }

    /// AEAD-encrypts a `Channel::Media` frame (`Mode B`).
    pub fn encrypt_media(&mut self, frame: &Frame) -> Result<Vec<u8>, ClientError> {
        let key = self.keys.key_for(Channel::Media, self.local_dir);
        Ok(encrypt_record(
            key,
            Channel::Media,
            self.local_dir,
            &mut self.media_tx_nonce,
            frame,
        )?)
    }

    pub(crate) fn take_control_sender(&mut self) -> ControlSendCipher {
        let mut nonce = NonceCounter::new();
        std::mem::swap(&mut nonce, &mut self.ctrl_tx_nonce);
        let seq = self.next_ctrl_seq.swap(1, Ordering::Relaxed);
        ControlSendCipher {
            key: *self.keys.key_for(Channel::Control, self.local_dir),
            local_dir: self.local_dir,
            nonce,
            session_epoch: self.session_epoch,
            next_seq: AtomicU32::new(seq),
        }
    }

    pub(crate) fn take_media_sender(&mut self) -> MediaSendCipher {
        let mut nonce = NonceCounter::new();
        std::mem::swap(&mut nonce, &mut self.media_tx_nonce);
        let seq = self.next_media_seq.swap(1, Ordering::Relaxed);
        MediaSendCipher {
            key: *self.keys.key_for(Channel::Media, self.local_dir),
            local_dir: self.local_dir,
            nonce,
            session_epoch: self.session_epoch,
            next_seq: AtomicU32::new(seq),
        }
    }

    /// Decrypts a Mode B record on `channel`, forbidding Mode A (`0x00`) post-auth and
    /// strictly enforcing `frame.header.frame_type.expected_channel() == Some(channel)`.
    pub fn decrypt_and_validate(
        &mut self,
        channel: Channel,
        record: &[u8],
    ) -> Result<Frame, ClientError> {
        if record.first() == Some(&(EnvelopeKind::CleartextHandshake as u8)) {
            let ft_byte = record.get(1).copied().unwrap_or(0);
            return Err(ClientError::CleartextRejectedPostAuth(ft_byte));
        }

        let peer_dir = self.local_dir.opposite();
        let key = self.keys.key_for(channel, peer_dir);
        let guard = match channel {
            Channel::Control => &mut self.ctrl_rx_guard,
            Channel::Media => &mut self.media_rx_guard,
        };
        let frame = decrypt_record(key, channel, peer_dir, guard, record)?;

        if frame.header.frame_type.expected_channel() != Some(channel) {
            return Err(ClientError::ChannelMismatch {
                frame_type: frame.header.frame_type,
                expected: frame.header.frame_type.expected_channel(),
                actual: channel,
            });
        }

        Ok(frame)
    }
}

pub(crate) struct ControlSendCipher {
    key: [u8; 32],
    local_dir: Direction,
    nonce: NonceCounter,
    session_epoch: Instant,
    next_seq: AtomicU32,
}

impl ControlSendCipher {
    pub(crate) fn build_and_encrypt(
        &mut self,
        payload: FramePayload,
    ) -> Result<Vec<u8>, ClientError> {
        let ft = payload.frame_type();
        if ft.expected_channel() != Some(Channel::Control) {
            return Err(ClientError::ChannelMismatch {
                frame_type: ft,
                expected: ft.expected_channel(),
                actual: Channel::Control,
            });
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let ts = self.session_epoch.elapsed().as_micros() as u64;
        let frame = Frame::new(seq, ts, payload)?;
        Ok(encrypt_record(
            &self.key,
            Channel::Control,
            self.local_dir,
            &mut self.nonce,
            &frame,
        )?)
    }
}

pub(crate) struct MediaSendCipher {
    key: [u8; 32],
    local_dir: Direction,
    nonce: NonceCounter,
    session_epoch: Instant,
    next_seq: AtomicU32,
}

impl MediaSendCipher {
    pub(crate) fn build_and_encrypt(
        &mut self,
        payload: FramePayload,
    ) -> Result<(u32, Vec<u8>), ClientError> {
        let ft = payload.frame_type();
        if ft.expected_channel() != Some(Channel::Media) {
            return Err(ClientError::ChannelMismatch {
                frame_type: ft,
                expected: ft.expected_channel(),
                actual: Channel::Media,
            });
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let ts = self.session_epoch.elapsed().as_micros() as u64;
        let frame = Frame::new(seq, ts, payload)?;
        let record = encrypt_record(
            &self.key,
            Channel::Media,
            self.local_dir,
            &mut self.nonce,
            &frame,
        )?;
        Ok((seq, record))
    }
}

/// Returns `true` when `kind` is a direct LAN/P2P transport rather than a relay transport.
pub(crate) const fn is_lan_direct_kind(kind: TransportKind) -> bool {
    matches!(
        kind,
        TransportKind::WssLanDirect
            | TransportKind::QuicLanDirect
            | TransportKind::TcpLanDirect
    )
}

/// Grace period after LAN-to-relay fallback during which stale pre-upgrade lower-nonce packets
/// that were already queued on the relay pipe are silently discarded instead of tearing down
/// the session.
pub(crate) const LAN_FALLBACK_REPLAY_GRACE: Duration = Duration::from_secs(2);

/// Periodic keepalive interval sent over the underlying relay Control channel while a direct
/// LAN/P2P channel is active, preventing intermediate NATs/LBs from idling out the relay socket.
pub(crate) const LAN_ACTIVE_RELAY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// Serializes LAN/P2P direct upgrade attempts without aborting an in-flight `try_lan_upgrade`
/// when follow-up `LanCandidates` (e.g., STUN-enriched addresses) arrive.
pub(crate) struct LanUpgradeCoordinator {
    pending: Arc<Mutex<Option<LanCandidates>>>,
    notify: Arc<Notify>,
    task: Option<JoinHandle<()>>,
}

impl LanUpgradeCoordinator {
    pub(crate) fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(None)),
            notify: Arc::new(Notify::new()),
            task: None,
        }
    }

    pub(crate) fn submit(
        &mut self,
        cands: LanCandidates,
        transport: &Arc<dyn Transport>,
        stats: &Arc<RwLock<SessionStats>>,
        lan_notify: &Arc<Notify>,
    ) {
        {
            let mut slot = self.pending.lock().unwrap();
            let merged = merge_lan_candidates(slot.take(), cands);
            *slot = Some(merged);
        }
        if self.task.as_ref().is_none_or(|t| t.is_finished()) {
            let pending = Arc::clone(&self.pending);
            let notify = Arc::clone(&self.notify);
            let tr = Arc::clone(transport);
            let stats_clone = Arc::clone(stats);
            let lan_notify_clone = Arc::clone(lan_notify);
            self.task = Some(tokio::spawn(async move {
                loop {
                    let next = { pending.lock().unwrap().take() };
                    let Some(cands) = next else {
                        notify.notified().await;
                        continue;
                    };
                    if is_lan_direct_kind(tr.kind()) {
                        pending.lock().unwrap().take();
                        continue;
                    }
                    if let Ok(Some(new_kind)) = tr.try_lan_upgrade(cands).await {
                        {
                            let mut s = stats_clone.write().unwrap();
                            s.active_transport = Some(new_kind);
                        }
                        // Discard any pending follow-up candidates now that direct upgrade succeeded.
                        pending.lock().unwrap().take();
                        lan_notify_clone.notify_one();
                    }
                }
            }));
        }
        self.notify.notify_one();
    }

    pub(crate) fn abort(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        self.pending.lock().unwrap().take();
    }
}

impl Drop for LanUpgradeCoordinator {
    fn drop(&mut self) {
        self.abort();
    }
}

fn merge_lan_candidates(
    existing: Option<LanCandidates>,
    mut incoming: LanCandidates,
) -> LanCandidates {
    if let Some(prev) = existing {
        if prev.probe_token == incoming.probe_token {
            for addr in prev.addrs {
                if incoming.addrs.len() >= MAX_LAN_ADDRS {
                    break;
                }
                if !incoming.addrs.contains(&addr) {
                    incoming.addrs.push(addr);
                }
            }
        }
    }
    incoming
}

/// Spawns a lightweight background task that periodically sends relay-level keepalives while
/// a direct LAN/P2P link is active so the standby relay Control connection stays alive for
/// seamless fallback.
pub(crate) fn spawn_lan_relay_keepalive_task(transport: Arc<dyn Transport>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(LAN_ACTIVE_RELAY_KEEPALIVE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // consume immediate tick
        loop {
            ticker.tick().await;
            if is_lan_direct_kind(transport.kind()) {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    transport.send_keepalive(),
                )
                .await;
            }
        }
    })
}

/// Delivers a critical lifecycle/config/IDR event without silently dropping it during transient
/// input or frame bursts, while still bounding wait time so callers that drop/ignore `event_rx`
/// cannot deadlock the session loop.
pub(crate) async fn send_critical_event(tx: &mpsc::Sender<SessionEvent>, ev: SessionEvent) {
    match tx.try_send(ev) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
        Err(mpsc::error::TrySendError::Full(ev)) => {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), tx.send(ev)).await;
        }
    }
}

/// Decodes a pre-auth Mode A record on `Channel::Control` (`0x08..=0x0D` only).
/// Rejects Mode B (`0x01`), Media frames, LAN UDP probes, and non-Control frames.
pub fn decode_pre_auth_control(record: &[u8]) -> Result<Frame, ClientError> {
    let frame = decode_cleartext_for(record, Channel::Control, false, false)?;
    if frame.header.frame_type.expected_channel() != Some(Channel::Control) {
        return Err(ClientError::ChannelMismatch {
            frame_type: frame.header.frame_type,
            expected: frame.header.frame_type.expected_channel(),
            actual: Channel::Control,
        });
    }
    Ok(frame)
}

pub(crate) fn handle_transport_notice(reply: RelayReply) -> Option<ClientError> {
    match reply.status {
        RelayStatus::RegisteredWaiting | RelayStatus::PeerPaired | RelayStatus::MediaBound => None,
        RelayStatus::PeerDisconnected => Some(ClientError::PeerDisconnected(reply.reason)),
        RelayStatus::ReplacedByNewSession => Some(ClientError::ReplacedByNewSession),
        RelayStatus::AuthRejected => Some(ClientError::RelayAuthRejected(reply.reason)),
    }
}

/// Helper converting a [`TransportMessage`] on `Channel::Control` into raw wire record bytes
/// or returning a fatal notice error.
pub(crate) fn extract_wire_record(msg: TransportMessage) -> Result<Option<bytes::Bytes>, ClientError> {
    match msg {
        TransportMessage::WireRecord(bytes) => Ok(Some(bytes)),
        TransportMessage::RelayNotice(reply) => {
            if let Some(err) = handle_transport_notice(reply) {
                Err(err)
            } else {
                Ok(None)
            }
        }
    }
}

/// Helper extracting raw wire record bytes on `Channel::Media` and rejecting any `RelayNotice`.
pub(crate) fn extract_media_wire_record(
    msg: TransportMessage,
) -> Result<bytes::Bytes, ClientError> {
    match msg {
        TransportMessage::WireRecord(bytes) => Ok(bytes),
        TransportMessage::RelayNotice(reply) => Err(ClientError::Transport(format!(
            "unexpected relay notice {:?} on Media channel: {}",
            reply.status, reply.reason
        ))),
    }
}

/// Observable lifecycle state of a client or host session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Disconnected,
    Connecting,
    WaitingForPeer,
    Authenticating,
    Pairing,
    Connected { transport: TransportKind },
    Reconnecting { attempt: u32, next_retry_ms: u64 },
    AuthRejected { code: AuthRejectCode, reason: String },
    Replaced,
    Failed { reason: String },
}

/// Live session telemetry exposed to Host flow controller and Client/Android stats UI.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionStats {
    pub ewma_rtt_ms: f64,
    pub last_rtt_ms: u64,
    pub min_rtt_ms: u64,
    pub last_media_send_stall_ms: u64,
    pub last_sent_video_seq: u32,
    pub last_decoded_video_seq: u32,
    pub client_decode_ms: u16,
    pub client_recv_queue_depth: u16,
    pub tx_video_frames: u64,
    pub rx_video_frames: u64,
    pub tx_control_frames: u64,
    pub rx_control_frames: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub reconnect_count: u32,
    pub active_transport: Option<TransportKind>,
}

/// Decoded remote input event delivered to the Host control dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    MouseMoveRel(MouseMoveRel),
    MouseMoveAbs(MouseMoveAbs),
    MouseButton(MouseButtonEvent),
    MouseWheel(MouseWheel),
    TouchEvent(TouchEvent),
    KeyEvent(KeyEvent),
    UnicodeText(UnicodeText),
}

/// Typed events emitted by [`ClientSession`] and [`crate::host_session::HostSessionManager`].
#[derive(Debug, Clone)]
pub enum SessionEvent {
    StateChanged(SessionState),
    Authenticated {
        host_id_pub: [u8; 32],
    },
    PeerAuthenticated {
        device_id: String,
        device_name: String,
        capabilities: ClientCapabilities,
    },
    AuthRejected {
        code: AuthRejectCode,
        reason: String,
    },
    DevicePaired(TrustedDevice),
    DeviceRevoked {
        device_id: String,
    },
    SessionReplaced {
        old_device_id: String,
        new_device_id: String,
    },
    ProtocolViolation {
        channel: Channel,
        error: String,
    },
    VideoConfig(VideoConfig),
    VideoFrame {
        seq_id: u32,
        timestamp_us: u64,
        frame: VideoFrame,
    },
    /// Emitted when an intermediate non-IDR video frame had to be shed before delivery to the
    /// decoder queue; subsequent non-IDR frames are suppressed until the next IDR arrives.
    VideoDiscontinuity {
        last_seq_id: u32,
    },
    AudioConfig(AudioConfig),
    AudioFrame {
        seq_id: u32,
        timestamp_us: u64,
        frame: AudioFrame,
    },
    CursorState(CursorState),
    CursorImage(CursorImage),
    Clipboard(ClipboardSync),
    Input(InputEvent),
    DisplayConfig(DisplayConfig),
    QualityConfig(QualityConfig),
    MonitorList(MonitorList),
    SwitchMonitor(SwitchMonitor),
    MonitorsRequested,
    SystemAction(SystemAction),
    HostLockState(HostLockState),
    MediaAck(MediaAck),
    IdrRequested {
        reason: IdrReason,
    },
    StatsUpdated(SessionStats),
}

pub(crate) enum SessionCommand {
    SendControl {
        payload: FramePayload,
        reply: oneshot::Sender<Result<SendMetrics, ClientError>>,
    },
    SendMedia {
        payload: FramePayload,
        reply: oneshot::Sender<Result<SendMetrics, ClientError>>,
    },
    SwitchTransportMode(TransportMode),
    Disconnect,
}

/// Cloneable async control/media interface returned by [`crate::client_session::ClientSession`]
/// and [`crate::host_session::HostSessionManager`].
#[derive(Clone)]
pub struct SessionHandle {
    pub(crate) cmd_tx: mpsc::Sender<SessionCommand>,
    pub(crate) state_rx: watch::Receiver<SessionState>,
    pub(crate) stats: Arc<RwLock<SessionStats>>,
}

impl SessionHandle {
    async fn send_payload(
        &self,
        channel: Channel,
        payload: FramePayload,
    ) -> Result<SendMetrics, ClientError> {
        let (tx, rx) = oneshot::channel();
        let cmd = match channel {
            Channel::Control => SessionCommand::SendControl { payload, reply: tx },
            Channel::Media => SessionCommand::SendMedia { payload, reply: tx },
        };
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| ClientError::Closed)?;
        rx.await.map_err(|_| ClientError::Closed)?
    }

    pub fn state(&self) -> SessionState {
        self.state_rx.borrow().clone()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<SessionState> {
        self.state_rx.clone()
    }

    pub fn stats(&self) -> SessionStats {
        self.stats.read().unwrap().clone()
    }

    pub async fn send_mouse_move_rel(&self, ev: MouseMoveRel) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::MouseMoveRel(ev))
            .await
    }

    pub async fn send_mouse_move_abs(&self, ev: MouseMoveAbs) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::MouseMoveAbs(ev))
            .await
    }

    pub async fn send_mouse_button(
        &self,
        ev: MouseButtonEvent,
    ) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::MouseButton(ev))
            .await
    }

    pub async fn send_mouse_wheel(&self, ev: MouseWheel) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::MouseWheel(ev))
            .await
    }

    pub async fn send_touch_event(&self, ev: TouchEvent) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::TouchEvent(ev))
            .await
    }

    pub async fn send_key_event(&self, ev: KeyEvent) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::KeyEvent(ev))
            .await
    }

    pub async fn send_unicode_text(&self, text: String) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::UnicodeText(UnicodeText { text }))
            .await
    }

    pub async fn send_clipboard(&self, sync: ClipboardSync) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::ClipboardSync(sync))
            .await
    }

    pub async fn send_display_config(
        &self,
        cfg: DisplayConfig,
    ) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::DisplayConfig(cfg))
            .await
    }

    pub async fn send_quality_config(
        &self,
        cfg: QualityConfig,
    ) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::QualityConfig(cfg))
            .await
    }

    pub async fn send_monitor_list(&self, list: MonitorList) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::MonitorList(list))
            .await
    }

    pub async fn switch_monitor(&self, monitor_index: u32) -> Result<SendMetrics, ClientError> {
        self.send_payload(
            Channel::Control,
            FramePayload::SwitchMonitor(SwitchMonitor { monitor_index }),
        )
        .await
    }

    pub async fn request_monitors(&self) -> Result<SendMetrics, ClientError> {
        self.send_payload(
            Channel::Control,
            FramePayload::RequestMonitors(RequestMonitors {}),
        )
        .await
    }

    pub async fn send_system_action(&self, action: SystemAction) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::SystemAction(action))
            .await
    }

    pub async fn send_host_lock_state(&self, state: HostLockState) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::HostLockState(state))
            .await
    }

    pub async fn send_media_ack(&self, ack: MediaAck) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::MediaAck(ack))
            .await
    }

    pub async fn request_idr(&self, reason: IdrReason) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::RequestIdr(RequestIdr { reason }))
            .await
    }

    pub async fn send_cursor_state(&self, state: CursorState) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::CursorState(state))
            .await
    }

    pub async fn send_cursor_image(&self, img: CursorImage) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::CursorImage(img))
            .await
    }

    pub async fn send_video_config(&self, cfg: VideoConfig) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Media, FramePayload::VideoConfig(cfg))
            .await
    }

    pub async fn send_video_frame(&self, frame: VideoFrame) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Media, FramePayload::VideoFrame(frame))
            .await
    }

    pub async fn send_audio_config(&self, cfg: AudioConfig) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Media, FramePayload::AudioConfig(cfg))
            .await
    }

    pub async fn send_audio_frame(&self, frame: AudioFrame) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Media, FramePayload::AudioFrame(frame))
            .await
    }

    pub async fn switch_transport_mode(&self, mode: TransportMode) -> Result<(), ClientError> {
        self.cmd_tx
            .send(SessionCommand::SwitchTransportMode(mode))
            .await
            .map_err(|_| ClientError::Closed)
    }

    pub async fn disconnect(&self) -> Result<(), ClientError> {
        let _ = self.cmd_tx.send(SessionCommand::Disconnect).await;
        Ok(())
    }
}
