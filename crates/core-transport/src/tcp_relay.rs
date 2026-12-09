use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio::time::Instant;
use url::Url;

use core_proto::{
    encode_quic_record, Channel, RawTcpChallenge, RawTcpRegisterPacket, RelayReply, RelayStatus,
    MAX_RELAY_REPLY_MSG_LEN, MAX_WIRE_RECORD_LEN, RAW_TCP_CHALLENGE_MAGIC, RAW_TCP_MAGIC,
    RELAY_REPLY_HEADER_LEN, RELAY_REPLY_MAGIC, RELAY_VERSION,
};

use crate::error::TransportError;
use crate::traits::{
    SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig, TransportKind,
    TransportMessage,
};
use crate::wss::{connect_tcp_verified_addrs, normalize_and_validate_ws_url, resolve_ws_addrs};

const RAW_TCP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// Per-write stall timeout for `Channel::Media` (`12s`, matching RustDesk `SEND_TIMEOUT_VIDEO`).
const RAW_TCP_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);

pub(crate) fn configure_raw_tcp_client_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    // Leave OS TCP SO_SNDBUF / SO_RCVBUF autotuning enabled; pinning 1 MiB disables autotuning
    // and builds multi-second kernel bufferbloat on congested cross-border links.
    let sock = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(5));
    let _ = sock.set_tcp_keepalive(&keepalive);
}

async fn wait_ctrl_closed(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_epoch_changed(rx: &mut watch::Receiver<u64>, start_epoch: u64) {
    loop {
        if *rx.borrow() != start_epoch {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Cancellation-safe `[u32 BE len][body]` reader over a raw TCP half-stream.
pub(crate) struct TcpRecvState {
    stream: OwnedReadHalf,
    len_buf: [u8; 4],
    len_pos: usize,
    target_len: Option<usize>,
    body_buf: Vec<u8>,
    body_pos: usize,
}

impl TcpRecvState {
    pub(crate) fn new(stream: OwnedReadHalf) -> Self {
        Self {
            stream,
            len_buf: [0u8; 4],
            len_pos: 0,
            target_len: None,
            body_buf: Vec::new(),
            body_pos: 0,
        }
    }

    pub(crate) async fn read_record(&mut self) -> Result<Vec<u8>, TransportError> {
        if self.target_len.is_none() {
            while self.len_pos < 4 {
                match self.stream.read(&mut self.len_buf[self.len_pos..]).await {
                    Ok(0) => return Err(TransportError::Closed),
                    Ok(n) => self.len_pos += n,
                    Err(e) => return Err(TransportError::Io(e)),
                }
            }
            let len = u32::from_be_bytes(self.len_buf) as usize;
            if len > MAX_WIRE_RECORD_LEN {
                self.len_pos = 0;
                return Err(core_proto::ProtoError::OversizedPayload {
                    len,
                    max: MAX_WIRE_RECORD_LEN,
                }
                .into());
            }
            self.target_len = Some(len);
            self.body_buf = if len > 0 { vec![0u8; len] } else { Vec::new() };
            self.body_pos = 0;
        }

        let len = self.target_len.unwrap_or(0);
        while self.body_pos < len {
            match self.stream.read(&mut self.body_buf[self.body_pos..len]).await {
                Ok(0) => return Err(TransportError::Closed),
                Ok(n) => self.body_pos += n,
                Err(e) => return Err(TransportError::Io(e)),
            }
        }

        let out = std::mem::take(&mut self.body_buf);
        self.len_pos = 0;
        self.target_len = None;
        self.body_pos = 0;
        Ok(out)
    }
}

async fn read_raw_tcp_challenge(stream: &mut TcpStream) -> Result<RawTcpChallenge, TransportError> {
    let mut head = [0u8; 21];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|_| TransportError::Closed)?;
    if head[0..4] != RAW_TCP_CHALLENGE_MAGIC {
        return Err(core_proto::ProtoError::InvalidMagic.into());
    }
    let extra = match head[20] {
        0 => 0usize,
        4 => 6usize,
        6 => 18usize,
        other => {
            return Err(core_proto::ProtoError::InvalidPayload(format!(
                "invalid raw tcp reflected addr family {other}"
            ))
            .into());
        }
    };
    let mut full = Vec::with_capacity(21 + extra);
    full.extend_from_slice(&head);
    if extra > 0 {
        let mut tail = vec![0u8; extra];
        stream
            .read_exact(&mut tail)
            .await
            .map_err(|_| TransportError::Closed)?;
        full.extend_from_slice(&tail);
    }
    Ok(RawTcpChallenge::decode(&full)?)
}

async fn read_raw_relay_reply(stream: &mut TcpStream) -> Result<RelayReply, TransportError> {
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|_| TransportError::Closed)?;
    if hdr[0..2] != RELAY_REPLY_MAGIC {
        return Err(core_proto::ProtoError::InvalidMagic.into());
    }
    if hdr[2] != RELAY_VERSION {
        return Err(core_proto::ProtoError::UnsupportedVersion(hdr[2]).into());
    }
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if msg_len > MAX_RELAY_REPLY_MSG_LEN {
        return Err(core_proto::ProtoError::OversizedPayload {
            len: msg_len,
            max: MAX_RELAY_REPLY_MSG_LEN,
        }
        .into());
    }
    let mut full = Vec::with_capacity(RELAY_REPLY_HEADER_LEN + msg_len);
    full.extend_from_slice(&hdr);
    if msg_len > 0 {
        let mut reason = vec![0u8; msg_len];
        stream
            .read_exact(&mut reason)
            .await
            .map_err(|_| TransportError::Closed)?;
        full.extend_from_slice(&reason);
    }
    Ok(RelayReply::decode(&full)?)
}

async fn dial_and_register_raw_tcp(
    url: &Url,
    config: &TransportConnectConfig,
    channel: Channel,
    timeout: Duration,
) -> Result<(TcpStream, RawTcpChallenge, RelayReply), TransportError> {
    let (addrs, enforce_local_ip) = resolve_ws_addrs(url, &config.endpoint).await?;

    let stage = if channel == Channel::Control {
        "raw_tcp_control_handshake"
    } else {
        "raw_tcp_media_handshake"
    };

    tokio::time::timeout(timeout, async {
        let mut tcp = connect_tcp_verified_addrs(&addrs, enforce_local_ip).await?;
        configure_raw_tcp_client_socket(&tcp);

        tcp.write_all(&RAW_TCP_MAGIC).await?;
        let challenge = read_raw_tcp_challenge(&mut tcp).await?;

        let pkt = RawTcpRegisterPacket::new_signed(
            config.role,
            channel,
            config.conn_id,
            &config.room_id,
            &config.endpoint.relay_token,
            &challenge.nonce,
        )?;
        let encoded = pkt.encode()?;
        tcp.write_all(&encoded).await?;

        let reply = read_raw_relay_reply(&mut tcp).await?;
        if reply.status == RelayStatus::AuthRejected {
            return Err(TransportError::RelayAuthRejected {
                reason: reply.reason,
            });
        }
        Ok((tcp, challenge, reply))
    })
    .await
    .map_err(|_| TransportError::Timeout {
        stage,
        timeout_ms: timeout.as_millis() as u64,
    })?
}

/// RustDesk-style Raw TCP Relay transport (`"RPT1"` multiplexed on the relay TCP port).
///
/// - Zero outer TLS (all payload records are already ChaCha20-Poly1305 E2EE with X25519 + Ed25519).
/// - Zero WebSocket framing / XOR masking overhead.
/// - Challenge-response HMAC-SHA256 authentication (`RPN1` -> `RPR1`, zero plaintext token on wire).
/// - Dedicated Media TCP socket enters zero-copy `tokio::io::copy_bidirectional` on `relay-server`.
pub struct RawTcpTransport {
    url: Url,
    config: TransportConnectConfig,
    initial_control_status: RelayStatus,
    reflected_public_addr: Option<SocketAddr>,
    supports_keepalive: bool,
    ctrl_tx: Mutex<Option<OwnedWriteHalf>>,
    ctrl_rx: Mutex<Option<TcpRecvState>>,
    media_tx: Mutex<Option<OwnedWriteHalf>>,
    media_rx: Mutex<Option<TcpRecvState>>,
    media_init_lock: Mutex<()>,
    media_open: AtomicBool,
    media_epoch: AtomicU64,
    media_cancel_tx: watch::Sender<u64>,
    _media_cancel_rx: watch::Receiver<u64>,
    ctrl_closed_tx: watch::Sender<bool>,
    _ctrl_closed_rx: watch::Receiver<bool>,
    media_closed_tx: watch::Sender<bool>,
    _media_closed_rx: watch::Receiver<bool>,
    ctrl_stall: Arc<StallTracker>,
    media_stall: Arc<StallTracker>,
}

impl RawTcpTransport {
    /// Connects `Channel::Control` over Raw TCP (`RPT1`) using the host/port of `endpoint.wss_url`.
    pub async fn connect_control(config: TransportConnectConfig) -> Result<Self, TransportError> {
        let (url, _host) = normalize_and_validate_ws_url(&config.endpoint)?;
        let timeout_ms = if config.wss_connect_timeout_ms == crate::traits::DEFAULT_WSS_CONNECT_TIMEOUT_MS {
            RAW_TCP_HANDSHAKE_TIMEOUT.as_millis() as u64
        } else {
            config.wss_connect_timeout_ms.clamp(2_000, 10_000)
        };
        let timeout = Duration::from_millis(timeout_ms);
        let (tcp, challenge, reply) =
            dial_and_register_raw_tcp(&url, &config, Channel::Control, timeout).await?;
        let supports_keepalive = reply.supports_raw_tcp_keepalive();

        let (read_half, write_half) = tcp.into_split();
        let (ctrl_closed_tx, _ctrl_closed_rx) = watch::channel(false);
        let (media_closed_tx, _media_closed_rx) = watch::channel(false);
        let (media_cancel_tx, _media_cancel_rx) = watch::channel(0u64);

        Ok(Self {
            url,
            config,
            initial_control_status: reply.status,
            reflected_public_addr: challenge.reflected_addr,
            supports_keepalive,
            ctrl_tx: Mutex::new(Some(write_half)),
            ctrl_rx: Mutex::new(Some(TcpRecvState::new(read_half))),
            media_tx: Mutex::new(None),
            media_rx: Mutex::new(None),
            media_init_lock: Mutex::new(()),
            media_open: AtomicBool::new(false),
            media_epoch: AtomicU64::new(0),
            media_cancel_tx,
            _media_cancel_rx,
            ctrl_closed_tx,
            _ctrl_closed_rx,
            media_closed_tx,
            _media_closed_rx,
            ctrl_stall: Arc::new(StallTracker::new()),
            media_stall: Arc::new(StallTracker::new()),
        })
    }

    /// Returns the NAT-reflected public TCP `SocketAddr` observed by `relay-server` during `RPN1`.
    pub fn reflected_public_addr(&self) -> Option<SocketAddr> {
        self.reflected_public_addr
    }

    /// Returns `true` if the relay advertised backward-compatible `rpt-ka=1` keepalive support.
    pub fn supports_keepalive(&self) -> bool {
        self.supports_keepalive
    }
}

#[async_trait]
impl Transport for RawTcpTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::TcpRelay
    }

    fn conn_id(&self) -> u64 {
        self.config.conn_id
    }

    fn initial_control_status(&self) -> RelayStatus {
        self.initial_control_status
    }

    fn is_media_open(&self) -> bool {
        self.media_open.load(Ordering::Acquire)
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        let framed = encode_quic_record(record)?;
        let (tx_mutex, stall, closed_tx) = match channel {
            Channel::Control => (&self.ctrl_tx, &self.ctrl_stall, &self.ctrl_closed_tx),
            Channel::Media => (&self.media_tx, &self.media_stall, &self.media_closed_tx),
        };
        let mut closed_rx = closed_tx.subscribe();
        let closed_err = || match channel {
            Channel::Control => TransportError::Closed,
            Channel::Media => TransportError::MediaNotOpen,
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let mut guard = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(closed_err());
                    }
                    continue;
                }
                g = tx_mutex.lock() => break g,
            }
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let write_half = guard.as_mut().ok_or_else(closed_err)?;

        let started = Instant::now();
        let write_outcome: Result<(), TransportError> = if channel == Channel::Media {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    let _ = res;
                    Err(closed_err())
                }
                timed = tokio::time::timeout(RAW_TCP_MEDIA_WRITE_TIMEOUT, write_half.write_all(&framed)) => {
                    match timed {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(e)) => Err(TransportError::Io(e)),
                        Err(_) => Err(TransportError::Timeout {
                            stage: "raw_tcp_media_write",
                            timeout_ms: RAW_TCP_MEDIA_WRITE_TIMEOUT.as_millis() as u64,
                        }),
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    let _ = res;
                    Err(closed_err())
                }
                write_res = write_half.write_all(&framed) => {
                    write_res.map_err(TransportError::Io)
                }
            }
        };
        if let Err(err) = write_outcome {
            // Drop the write half after any cancellation, I/O error, or write timeout so a
            // partially written length-prefixed record can never corrupt subsequent framing.
            *guard = None;
            if channel == Channel::Media {
                self.media_open.store(false, Ordering::Release);
            }
            let _ = closed_tx.send(true);
            return Err(err);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        let (rx_mutex, closed_tx) = match channel {
            Channel::Control => (&self.ctrl_rx, &self.ctrl_closed_tx),
            Channel::Media => (&self.media_rx, &self.media_closed_tx),
        };
        let mut closed_rx = closed_tx.subscribe();
        let closed_err = || match channel {
            Channel::Control => TransportError::Closed,
            Channel::Media => TransportError::MediaNotOpen,
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let mut guard = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(closed_err());
                    }
                    continue;
                }
                g = rx_mutex.lock() => break g,
            }
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let state = guard.as_mut().ok_or_else(closed_err)?;

        let buf = loop {
            let rec = loop {
                tokio::select! {
                    biased;
                    res = closed_rx.changed() => {
                        if res.is_err() || *closed_rx.borrow() {
                            return Err(closed_err());
                        }
                        continue;
                    }
                    r = state.read_record() => break r?,
                }
            };
            if rec.is_empty() && channel == Channel::Control {
                // Ignore any 0-byte keepalive record on Control.
                continue;
            }
            break rec;
        };

        if buf.len() > MAX_WIRE_RECORD_LEN {
            return Err(core_proto::ProtoError::OversizedPayload {
                len: buf.len(),
                max: MAX_WIRE_RECORD_LEN,
            }
            .into());
        }
        if buf.starts_with(&RELAY_REPLY_MAGIC) {
            if channel == Channel::Control {
                let reply = RelayReply::decode(&buf)?;
                return Ok(TransportMessage::RelayNotice(reply));
            }
            return Err(core_proto::ProtoError::InvalidMagic.into());
        }
        Ok(TransportMessage::WireRecord(Bytes::from(buf)))
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        let _init_guard = self.media_init_lock.lock().await;
        if *self.ctrl_closed_tx.borrow() {
            return Err(TransportError::Closed);
        }
        if self.media_open.load(Ordering::Acquire) {
            return Ok(());
        }

        let start_epoch = self.media_epoch.load(Ordering::Acquire);
        let mut ctrl_closed_rx = self.ctrl_closed_tx.subscribe();
        let mut cancel_rx = self.media_cancel_tx.subscribe();

        let dial_timeout = Duration::from_millis(self.config.wss_connect_timeout_ms.clamp(2_000, 10_000));
        let dial_res = tokio::select! {
            biased;
            _ = wait_ctrl_closed(&mut ctrl_closed_rx) => return Err(TransportError::Closed),
            _ = wait_epoch_changed(&mut cancel_rx, start_epoch) => return Err(TransportError::MediaNotOpen),
            res = dial_and_register_raw_tcp(&self.url, &self.config, Channel::Media, dial_timeout) => res,
        };
        let (tcp, _challenge, _reply) = dial_res?;

        if *self.ctrl_closed_tx.borrow() || self.media_epoch.load(Ordering::Acquire) != start_epoch {
            drop(tcp);
            return Err(if *self.ctrl_closed_tx.borrow() {
                TransportError::Closed
            } else {
                TransportError::MediaNotOpen
            });
        }

        let (read_half, write_half) = tcp.into_split();
        let _ = self.media_closed_tx.send(false);
        *self.media_tx.lock().await = Some(write_half);
        *self.media_rx.lock().await = Some(TcpRecvState::new(read_half));
        self.media_open.store(true, Ordering::Release);
        Ok(())
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        let next_epoch = self.media_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.media_cancel_tx.send(next_epoch);
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);
        let old_tx = self.media_tx.lock().await.take();
        let old_rx = self.media_rx.lock().await.take();
        if let Some(mut tx) = old_tx {
            let _ = tx.shutdown().await;
        }
        drop(old_rx);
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

    async fn send_keepalive(&self) -> Result<(), TransportError> {
        if !self.supports_keepalive {
            // Preserve 100% compatibility with legacy v0.4.0 relays that do not advertise rpt-ka=1.
            return Ok(());
        }
        let mut closed_rx = self.ctrl_closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let mut guard = loop {
            tokio::select! {
                biased;
                res = closed_rx.changed() => {
                    if res.is_err() || *closed_rx.borrow() {
                        return Err(TransportError::Closed);
                    }
                    continue;
                }
                g = self.ctrl_tx.lock() => break g,
            }
        };
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let write_half = guard.as_mut().ok_or(TransportError::Closed)?;
        tokio::select! {
            biased;
            res = closed_rx.changed() => {
                let _ = res;
                return Err(TransportError::Closed);
            }
            write_res = write_half.write_all(&[0u8; 4]) => {
                write_res.map_err(TransportError::Io)?;
            }
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), TransportError> {
        let _ = self.ctrl_closed_tx.send(true);
        let _ = self.close_media().await;
        let old_tx = self.ctrl_tx.lock().await.take();
        let old_rx = self.ctrl_rx.lock().await.take();
        if let Some(mut tx) = old_tx {
            let _ = tx.shutdown().await;
        }
        drop(old_rx);
        Ok(())
    }
}
