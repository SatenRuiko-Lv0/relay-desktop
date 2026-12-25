use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use zeroize::Zeroize;

use core_proto::frame::MAX_LAN_ADDRS;
use core_proto::{
    decode_cleartext_for, decrypt_record_with_cipher, encrypt_record_with_cipher, AudioConfig,
    AudioFrame, AuthRejectCode, Channel, ClientCapabilities, ClipboardSync, CursorImage,
    CursorState, Direction, DirectionalCipher, DisplayConfig, EnvelopeKind, Frame, FramePayload,
    HostLockState, IdrReason, KeyEvent, LanCandidates, MediaAck, MonitorList, MouseButtonEvent,
    MouseMoveAbs, MouseMoveRel, MouseWheel, NonceCounter, QualityConfig, RelayReply, RelayStatus,
    ReplayGuard, RequestIdr, RequestMonitors, SessionKeys, SessionModeConfig, SwitchMonitor,
    SystemAction, TouchEvent, TrustedDevice, UnicodeText, VideoConfig, VideoFrame,
};
use core_transport::{
    DirectPathKind, SendMetrics, Transport, TransportKind, TransportMessage, TransportMode,
};

use crate::error::ClientError;

/// Per-session directional AEAD cipher state (`Mode B` ChaCha20-Poly1305)
/// enforcing monotonic nonces and strict `expected_channel() == Some(channel)` guards.
pub struct AeadSession {
    keys: SessionKeys,
    local_dir: Direction,
    ctrl_tx_cipher: DirectionalCipher,
    ctrl_rx_cipher: DirectionalCipher,
    media_tx_cipher: DirectionalCipher,
    media_rx_cipher: DirectionalCipher,
    ctrl_tx_nonce: Option<NonceCounter>,
    ctrl_rx_guard: ReplayGuard,
    media_tx_nonce: Option<NonceCounter>,
    media_rx_guard: ReplayGuard,
    session_epoch: Instant,
    next_ctrl_seq: AtomicU32,
    next_media_seq: AtomicU32,
}

impl AeadSession {
    /// Constructs an `AeadSession` for `local_dir` (`ClientToHost` on Client, `HostToClient` on Host).
    pub fn new(keys: SessionKeys, local_dir: Direction) -> Self {
        let peer_dir = local_dir.opposite();
        let ctrl_tx_cipher =
            DirectionalCipher::new_with_suite(keys.key_for(Channel::Control, local_dir), keys.cipher_suite)
                .expect("32-byte key");
        let ctrl_rx_cipher =
            DirectionalCipher::new_with_suite(keys.key_for(Channel::Control, peer_dir), keys.cipher_suite)
                .expect("32-byte key");
        let media_tx_cipher =
            DirectionalCipher::new_with_suite(keys.key_for(Channel::Media, local_dir), keys.cipher_suite)
                .expect("32-byte key");
        let media_rx_cipher =
            DirectionalCipher::new_with_suite(keys.key_for(Channel::Media, peer_dir), keys.cipher_suite)
                .expect("32-byte key");
        Self {
            keys,
            local_dir,
            ctrl_tx_cipher,
            ctrl_rx_cipher,
            media_tx_cipher,
            media_rx_cipher,
            ctrl_tx_nonce: Some(NonceCounter::new()),
            ctrl_rx_guard: ReplayGuard::with_sliding_window(),
            media_tx_nonce: Some(NonceCounter::new()),
            media_rx_guard: ReplayGuard::with_media_sliding_window(),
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
        mut payload: FramePayload,
    ) -> Result<Vec<u8>, ClientError> {
        let ft = payload.frame_type();
        if ft.expected_channel() != Some(channel) {
            payload.zeroize();
            return Err(ClientError::ChannelMismatch {
                frame_type: ft,
                expected: ft.expected_channel(),
                actual: channel,
            });
        }
        match Frame::new(self.next_seq(channel), self.next_timestamp_us(), payload) {
            Ok(mut frame) => {
                let enc = match channel {
                    Channel::Control => self.encrypt_control(&frame),
                    Channel::Media => self.encrypt_media(&frame),
                };
                frame.payload.zeroize();
                enc
            }
            Err(e) => Err(ClientError::from(e)),
        }
    }

    /// AEAD-encrypts a `Channel::Control` frame (`Mode B`).
    pub fn encrypt_control(&mut self, frame: &Frame) -> Result<Vec<u8>, ClientError> {
        let nonce = self
            .ctrl_tx_nonce
            .as_mut()
            .ok_or_else(|| ClientError::Transport("control send cipher already taken".into()))?;
        Ok(encrypt_record_with_cipher(
            &self.ctrl_tx_cipher,
            Channel::Control,
            self.local_dir,
            nonce,
            frame,
        )?)
    }

    /// AEAD-encrypts a `Channel::Media` frame (`Mode B`).
    pub fn encrypt_media(&mut self, frame: &Frame) -> Result<Vec<u8>, ClientError> {
        let nonce = self
            .media_tx_nonce
            .as_mut()
            .ok_or_else(|| ClientError::Transport("media send cipher already taken".into()))?;
        Ok(encrypt_record_with_cipher(
            &self.media_tx_cipher,
            Channel::Media,
            self.local_dir,
            nonce,
            frame,
        )?)
    }

    pub(crate) fn take_control_sender(&mut self) -> ControlSendCipher {
        let nonce = self
            .ctrl_tx_nonce
            .take()
            .expect("control send cipher already taken");
        let seq = self.next_ctrl_seq.swap(1, Ordering::Relaxed);
        let cipher = DirectionalCipher::new_with_suite(
            self.keys.key_for(Channel::Control, self.local_dir),
            self.keys.cipher_suite,
        )
        .expect("32-byte key");
        ControlSendCipher {
            cipher,
            local_dir: self.local_dir,
            nonce,
            session_epoch: self.session_epoch,
            next_seq: AtomicU32::new(seq),
        }
    }

    pub(crate) fn take_media_sender(&mut self) -> MediaSendCipher {
        let nonce = self
            .media_tx_nonce
            .take()
            .expect("media send cipher already taken");
        let seq = self.next_media_seq.swap(1, Ordering::Relaxed);
        let cipher = DirectionalCipher::new_with_suite(
            self.keys.key_for(Channel::Media, self.local_dir),
            self.keys.cipher_suite,
        )
        .expect("32-byte key");
        MediaSendCipher {
            cipher,
            local_dir: self.local_dir,
            nonce,
            session_epoch: self.session_epoch,
            next_seq: AtomicU32::new(seq),
            next_video_seq: AtomicU16::new(1),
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
        let (cipher, guard) = match channel {
            Channel::Control => (&self.ctrl_rx_cipher, &mut self.ctrl_rx_guard),
            Channel::Media => (&self.media_rx_cipher, &mut self.media_rx_guard),
        };
        let frame = decrypt_record_with_cipher(cipher, channel, peer_dir, guard, record)?;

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
    cipher: DirectionalCipher,
    local_dir: Direction,
    nonce: NonceCounter,
    session_epoch: Instant,
    next_seq: AtomicU32,
}

impl ControlSendCipher {
    pub(crate) fn build_and_encrypt(
        &mut self,
        mut payload: FramePayload,
    ) -> Result<Vec<u8>, ClientError> {
        let ft = payload.frame_type();
        if ft.expected_channel() != Some(Channel::Control) {
            payload.zeroize();
            return Err(ClientError::ChannelMismatch {
                frame_type: ft,
                expected: ft.expected_channel(),
                actual: Channel::Control,
            });
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let ts = self.session_epoch.elapsed().as_micros() as u64;
        let mut frame = Frame::new(seq, ts, payload)?;
        let res = encrypt_record_with_cipher(
            &self.cipher,
            Channel::Control,
            self.local_dir,
            &mut self.nonce,
            &frame,
        );
        frame.payload.zeroize();
        Ok(res?)
    }
}

pub(crate) struct MediaSendCipher {
    cipher: DirectionalCipher,
    local_dir: Direction,
    nonce: NonceCounter,
    session_epoch: Instant,
    next_seq: AtomicU32,
    next_video_seq: AtomicU16,
}

fn next_nonzero_u16(counter: &AtomicU16) -> u16 {
    loop {
        let cur = counter.load(Ordering::Relaxed);
        let val = if cur == 0 { 1 } else { cur };
        let next = if val == u16::MAX { 1 } else { val + 1 };
        if counter
            .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return val;
        }
    }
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
        let is_video_frame = matches!(payload, FramePayload::VideoFrame(_));
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let ts = self.session_epoch.elapsed().as_micros() as u64;
        let mut frame = Frame::new(seq, ts, payload)?;
        if is_video_frame {
            frame.header.reserved = next_nonzero_u16(&self.next_video_seq);
        }
        let record = encrypt_record_with_cipher(
            &self.cipher,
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
            | TransportKind::NoiseUdpLanDirect
    )
}

/// Extracts the 64-bit big-endian AEAD wire nonce from a Mode B record header, if present.
pub(crate) fn extract_aead_nonce(bytes: &[u8]) -> Option<u64> {
    (bytes.len() >= 9 && bytes[0] == EnvelopeKind::Aead as u8).then(|| {
        let mut nb = [0u8; 8];
        nb.copy_from_slice(&bytes[1..9]);
        u64::from_be_bytes(nb)
    })
}

/// Grace period after LAN-to-relay fallback during which stale pre-upgrade lower-nonce packets
/// that were already queued on the relay pipe are silently discarded instead of tearing down
/// the session.
pub(crate) const LAN_FALLBACK_REPLAY_GRACE: Duration = Duration::from_secs(2);

/// Periodic keepalive interval sent over the underlying relay Control channel while a direct
/// LAN/P2P channel is active, preventing intermediate NATs/LBs from idling out the relay socket.
pub(crate) const LAN_ACTIVE_RELAY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

type PendingUpgradeSlot = Arc<Mutex<Option<(LanCandidates, Option<u32>)>>>;

/// Serializes LAN/P2P direct upgrade attempts without aborting an in-flight `try_lan_upgrade`
/// when follow-up `LanCandidates` (e.g., STUN-enriched addresses) arrive.
pub(crate) struct LanUpgradeCoordinator {
    pending: PendingUpgradeSlot,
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
        relay_ewma_rtt_ms: Option<u32>,
        transport: &Arc<dyn Transport>,
        stats: &Arc<RwLock<SessionStats>>,
        lan_notify: &Arc<Notify>,
    ) {
        {
            let mut slot = self.pending.lock().unwrap();
            let prev = slot.take();
            let prev_rtt = prev.as_ref().and_then(|(_, r)| *r);
            let merged = merge_lan_candidates(prev.map(|(c, _)| c), cands);
            *slot = Some((merged, relay_ewma_rtt_ms.or(prev_rtt)));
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
                    let Some((cands, rtt_hint)) = next else {
                        notify.notified().await;
                        continue;
                    };
                    if is_lan_direct_kind(tr.kind()) {
                        pending.lock().unwrap().take();
                        continue;
                    }
                    let live_rtt = rtt_hint.or_else(|| {
                        let ewma = stats_clone.read().unwrap().ewma_rtt_ms;
                        if ewma > 0.0 {
                            Some(ewma.round() as u32)
                        } else {
                            None
                        }
                    });
                    if let Ok(Some(new_kind)) =
                        tr.try_lan_upgrade_with_relay_rtt(cands, live_rtt).await
                    {
                        sync_stats_direct_fields(&stats_clone, tr.as_ref(), new_kind);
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

const P2P_FALLBACK_BACKOFF_SECS: [u64; 5] = [15, 30, 60, 120, 300];

pub(crate) struct P2pRefreshState {
    pub(crate) enabled: bool,
    pub(crate) discovery_rx: Option<oneshot::Receiver<Option<LanCandidates>>>,
    discovery_task: Option<JoinHandle<()>>,
    last_sent_local_cands: Option<LanCandidates>,
    pub(crate) last_peer_cands: Option<LanCandidates>,
    pub(crate) retry_at: Option<Instant>,
    backoff_idx: usize,
}

impl P2pRefreshState {
    pub(crate) fn spawn_discovery_task(
        transport: &Arc<dyn Transport>,
    ) -> (oneshot::Receiver<Option<LanCandidates>>, JoinHandle<()>) {
        let (tx, rx) = oneshot::channel();
        let tr = Arc::clone(transport);
        let task = tokio::spawn(async move {
            let _ = tx.send(tr.discover_local_lan_candidates().await);
        });
        (rx, task)
    }

    pub(crate) fn new(
        enabled: bool,
        last_sent_local_cands: Option<LanCandidates>,
        discovery: Option<(oneshot::Receiver<Option<LanCandidates>>, JoinHandle<()>)>,
    ) -> Self {
        let (discovery_rx, discovery_task) = match discovery {
            Some((rx, task)) => (Some(rx), Some(task)),
            None => (None, None),
        };
        Self {
            enabled,
            discovery_rx,
            discovery_task,
            last_sent_local_cands,
            last_peer_cands: None,
            retry_at: None,
            backoff_idx: 0,
        }
    }

    pub(crate) fn clear_discovery(&mut self) {
        self.discovery_rx = None;
        if let Some(task) = self.discovery_task.take() {
            task.abort();
        }
    }

    pub(crate) fn spawn_discovery(&mut self, transport: &Arc<dyn Transport>) {
        self.clear_discovery();
        if !self.enabled {
            return;
        }
        let (rx, task) = Self::spawn_discovery_task(transport);
        self.discovery_rx = Some(rx);
        self.discovery_task = Some(task);
    }

    pub(crate) fn on_discovery_finished(&mut self, cands: LanCandidates) -> Option<LanCandidates> {
        if self.last_sent_local_cands.as_ref() == Some(&cands) {
            None
        } else {
            self.last_sent_local_cands = Some(cands.clone());
            Some(cands)
        }
    }

    pub(crate) fn schedule_fallback_retry(&mut self, now: Instant) {
        if !self.enabled {
            self.retry_at = None;
            return;
        }
        let idx = self.backoff_idx.min(P2P_FALLBACK_BACKOFF_SECS.len() - 1);
        let delay = Duration::from_secs(P2P_FALLBACK_BACKOFF_SECS[idx]);
        self.backoff_idx = (idx + 1).min(P2P_FALLBACK_BACKOFF_SECS.len() - 1);
        self.retry_at = Some(now + delay);
    }

    pub(crate) fn on_direct_connected(&mut self) {
        self.retry_at = None;
        self.backoff_idx = 0;
    }

    pub(crate) fn reset_local_cache(&mut self) {
        self.last_sent_local_cands = None;
    }

    pub(crate) fn disable(&mut self) {
        self.enabled = false;
        self.clear_discovery();
        self.retry_at = None;
        self.backoff_idx = 0;
    }

    pub(crate) fn enable(&mut self) {
        self.enabled = true;
        self.retry_at = None;
        self.backoff_idx = 0;
        self.last_sent_local_cands = None;
    }
}

impl Drop for P2pRefreshState {
    fn drop(&mut self) {
        self.clear_discovery();
    }
}

pub(crate) fn sync_stats_direct_fields(
    stats: &Arc<RwLock<SessionStats>>,
    transport: &dyn Transport,
    current_kind: TransportKind,
) {
    let mut s = stats.write().unwrap();
    s.active_transport = Some(current_kind);
    s.direct_path = transport.direct_path_kind();
    s.direct_control_active = transport.direct_control_active();
}

pub(crate) fn clear_stats_transport(stats: &Arc<RwLock<SessionStats>>) {
    let mut s = stats.write().unwrap();
    s.active_transport = None;
    s.direct_path = DirectPathKind::None;
    s.direct_control_active = false;
}

pub(crate) fn live_ewma_rtt_ms(ewma_rtt_ms: f64) -> Option<u32> {
    if ewma_rtt_ms > 0.0 {
        Some(ewma_rtt_ms.round() as u32)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_p2p_set_enabled<F>(
    enabled: bool,
    mode_allows_p2p: bool,
    p2p: &mut P2pRefreshState,
    lan_upgrader: &mut LanUpgradeCoordinator,
    transport: &Arc<dyn Transport>,
    stats: &Arc<RwLock<SessionStats>>,
    lan_notify: &Arc<Notify>,
    relay_ewma_rtt_ms: Option<u32>,
    queue_ctrl: &F,
) where
    F: Fn(FramePayload, Option<oneshot::Sender<Result<SendMetrics, ClientError>>>),
{
    if !enabled {
        p2p.disable();
        lan_upgrader.abort();
        if is_lan_direct_kind(transport.kind())
            || transport.direct_path_kind() != DirectPathKind::None
        {
            transport.revert_direct_to_relay().await;
            lan_notify.notify_one();
        }
        return;
    }

    p2p.enable();
    if !mode_allows_p2p || is_lan_direct_kind(transport.kind()) {
        return;
    }
    if let Some(cands) = transport.local_lan_candidates() {
        if let Some(to_send) = p2p.on_discovery_finished(cands) {
            queue_ctrl(FramePayload::LanCandidates(to_send), None);
        }
    }
    p2p.spawn_discovery(transport);
    if let Some(peer_cands) = p2p.last_peer_cands.clone() {
        lan_upgrader.submit(peer_cands, relay_ewma_rtt_ms, transport, stats, lan_notify);
    }
}

pub(crate) fn handle_p2p_refresh_candidates(
    mode_allows_p2p: bool,
    p2p: &mut P2pRefreshState,
    lan_upgrader: &mut LanUpgradeCoordinator,
    transport: &Arc<dyn Transport>,
    stats: &Arc<RwLock<SessionStats>>,
    lan_notify: &Arc<Notify>,
    relay_ewma_rtt_ms: Option<u32>,
) {
    if !p2p.enabled || !mode_allows_p2p {
        return;
    }
    p2p.reset_local_cache();
    p2p.spawn_discovery(transport);
    if !is_lan_direct_kind(transport.kind()) {
        if let Some(peer_cands) = p2p.last_peer_cands.clone() {
            lan_upgrader.submit(peer_cands, relay_ewma_rtt_ms, transport, stats, lan_notify);
        }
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

/// Waits until `rx` observes `true` (or its sender closes), avoiding missed wakeups on `select!`.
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

/// Signals a background writer task to stop and awaits up to 250ms before aborting.
pub(crate) async fn stop_writer_task(stop_tx: &watch::Sender<bool>, mut task: JoinHandle<()>) {
    let _ = stop_tx.send(true);
    if tokio::time::timeout(Duration::from_millis(250), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// Delivers a critical lifecycle/config/IDR event without silently dropping it during transient
/// input or frame bursts, while still bounding wait time so callers that drop/ignore `event_rx`
/// cannot deadlock the session loop. Returns `true` only when the event was delivered.
pub(crate) async fn send_critical_event(tx: &mpsc::Sender<SessionEvent>, ev: SessionEvent) -> bool {
    match tx.try_send(ev) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(ev)) => matches!(
            tokio::time::timeout(std::time::Duration::from_millis(250), tx.send(ev)).await,
            Ok(Ok(()))
        ),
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
    pub direct_path: DirectPathKind,
    pub direct_control_active: bool,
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
        is_preview: bool,
    },
    SessionModeChanged(SessionModeConfig),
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
    SetP2pEnabled(bool),
    RefreshP2pCandidates,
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

    /// Enqueues a `Channel::Control` frame without blocking on the transport write path.
    /// Returns immediately once accepted by the session control loop (`TrySendError::Full`
    /// surfaces backpressure instead of stalling UI/input threads on TCP `write_all`).
    pub fn try_send_control(&self, payload: FramePayload) -> Result<(), ClientError> {
        let (tx, _rx) = oneshot::channel();
        self.cmd_tx
            .try_send(SessionCommand::SendControl { payload, reply: tx })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    ClientError::Transport("control send queue full (backpressure)".into())
                }
                mpsc::error::TrySendError::Closed(_) => ClientError::Closed,
            })
    }

    /// Enqueues a `Channel::Media` frame without blocking on the transport write path.
    /// Surfaces backpressure immediately when the session command queue is full.
    pub fn try_send_media(&self, payload: FramePayload) -> Result<(), ClientError> {
        let (tx, _rx) = oneshot::channel();
        self.cmd_tx
            .try_send(SessionCommand::SendMedia { payload, reply: tx })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    ClientError::Transport("media send queue full (backpressure)".into())
                }
                mpsc::error::TrySendError::Closed(_) => ClientError::Closed,
            })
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

    pub async fn send_session_mode(
        &self,
        cfg: SessionModeConfig,
    ) -> Result<SendMetrics, ClientError> {
        self.send_payload(Channel::Control, FramePayload::SessionModeConfig(cfg))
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

    pub async fn set_p2p_enabled(&self, enabled: bool) -> Result<(), ClientError> {
        self.cmd_tx
            .send(SessionCommand::SetP2pEnabled(enabled))
            .await
            .map_err(|_| ClientError::Closed)
    }

    pub async fn refresh_p2p_candidates(&self) -> Result<(), ClientError> {
        self.cmd_tx
            .send(SessionCommand::RefreshP2pCandidates)
            .await
            .map_err(|_| ClientError::Closed)
    }

    pub async fn disconnect(&self) -> Result<(), ClientError> {
        let _ = self.cmd_tx.send(SessionCommand::Disconnect).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_transport::TransportError;

    #[tokio::test]
    async fn p2p_refresh_state_aborts_stale_and_in_flight_discovery_tasks() {
        struct DropCounter(Arc<AtomicU32>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }

        struct HangingDiscoveryTransport {
            started: Arc<AtomicU32>,
            aborted: Arc<AtomicU32>,
        }

        #[async_trait::async_trait]
        impl Transport for HangingDiscoveryTransport {
            fn kind(&self) -> TransportKind {
                TransportKind::Wss
            }
            fn conn_id(&self) -> u64 {
                1
            }
            fn initial_control_status(&self) -> RelayStatus {
                RelayStatus::PeerPaired
            }
            async fn send(&self, _c: Channel, _r: &[u8]) -> Result<SendMetrics, TransportError> {
                Ok(SendMetrics { send_stall_ms: 0 })
            }
            async fn recv(&self, _c: Channel) -> Result<TransportMessage, TransportError> {
                std::future::pending().await
            }
            async fn open_media(&self) -> Result<(), TransportError> {
                Ok(())
            }
            async fn close_media(&self) -> Result<(), TransportError> {
                Ok(())
            }
            async fn discover_local_lan_candidates(&self) -> Option<LanCandidates> {
                self.started.fetch_add(1, Ordering::AcqRel);
                let _drop = DropCounter(Arc::clone(&self.aborted));
                std::future::pending::<()>().await;
                None
            }
            async fn close(&self) -> Result<(), TransportError> {
                Ok(())
            }
            fn is_media_open(&self) -> bool {
                false
            }
            fn stall_metrics(&self, _c: Channel) -> core_transport::StallMetrics {
                core_transport::StallMetrics::default()
            }
            fn take_media_peak_stall_ms(&self) -> u64 {
                0
            }
        }

        let started = Arc::new(AtomicU32::new(0));
        let aborted = Arc::new(AtomicU32::new(0));
        let tr: Arc<dyn Transport> = Arc::new(HangingDiscoveryTransport {
            started: Arc::clone(&started),
            aborted: Arc::clone(&aborted),
        });

        let mut state = P2pRefreshState::new(true, None, None);
        state.spawn_discovery(&tr);
        tokio::task::yield_now().await;
        // Overwrite first discovery with second -> aborts first task!
        state.spawn_discovery(&tr);
        tokio::task::yield_now().await;
        assert_eq!(aborted.load(Ordering::Acquire), 1);

        // Disable -> aborts second task!
        state.disable();
        tokio::task::yield_now().await;
        assert_eq!(aborted.load(Ordering::Acquire), 2);

        // Re-enable, spawn third, drop P2pRefreshState -> aborts third task!
        state.enable();
        state.spawn_discovery(&tr);
        tokio::task::yield_now().await;
        drop(state);
        tokio::task::yield_now().await;
        assert_eq!(started.load(Ordering::Acquire), 3);
        assert_eq!(aborted.load(Ordering::Acquire), 3);
    }

    #[test]
    fn is_lan_direct_kind_includes_noise_udp_lan_direct() {
        assert!(is_lan_direct_kind(TransportKind::WssLanDirect));
        assert!(is_lan_direct_kind(TransportKind::QuicLanDirect));
        assert!(is_lan_direct_kind(TransportKind::TcpLanDirect));
        assert!(is_lan_direct_kind(TransportKind::NoiseUdpLanDirect));
        assert!(!is_lan_direct_kind(TransportKind::Wss));
        assert!(!is_lan_direct_kind(TransportKind::Quic));
        assert!(!is_lan_direct_kind(TransportKind::TcpRelay));
        assert!(!is_lan_direct_kind(TransportKind::NoiseUdp));
        assert!(!is_lan_direct_kind(TransportKind::Mock));
    }

    #[test]
    fn take_senders_prevent_nonce_reuse_via_option() {
        let keys = SessionKeys {
            cipher_suite: core_proto::CipherSuite::ChaCha20Poly1305,
            k_h2c_ctrl: [0x11u8; 32],
            k_c2h_ctrl: [0x22u8; 32],
            k_h2c_media: [0x33u8; 32],
            k_c2h_media: [0x44u8; 32],
        };
        let mut aead = AeadSession::new(keys, Direction::ClientToHost);
        let _ctrl = aead.take_control_sender();
        let _media = aead.take_media_sender();
        let ping = Frame::new(
            1,
            0,
            FramePayload::PingPong(core_proto::PingPong {
                is_pong: false,
                timestamp_us: 1,
            }),
        )
        .unwrap();
        assert!(aead.encrypt_control(&ping).is_err());
        let vf = Frame::new(
            1,
            0,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65],
            }),
        )
        .unwrap();
        assert!(aead.encrypt_media(&vf).is_err());
    }
}
