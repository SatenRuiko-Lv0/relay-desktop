use std::io::IoSlice;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use rand::rngs::OsRng;
use rand::RngCore;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio::time::Instant;
use url::Url;

use core_proto::{
    Channel, ProtoError, RawTcpChallenge, RawTcpRegisterPacket, RawTcpServerProof, RelayReply,
    RelayStatus, MAX_CONTROL_WIRE_RECORD_LEN, MAX_RELAY_REPLY_MSG_LEN, MAX_WIRE_RECORD_LEN,
    RAW_TCP_CHALLENGE_MAGIC, RAW_TCP_MAGIC, RAW_TCP_SERVER_PROOF_LEN, RELAY_REPLY_HEADER_LEN,
    RELAY_REPLY_MAGIC, RELAY_VERSION,
};

use crate::error::TransportError;
use crate::traits::{
    wait_epoch_changed, wait_watch_true, ActiveWriteGuard, SendMetrics, StallMetrics, StallTracker,
    Transport, TransportConnectConfig, TransportKind, TransportMessage,
};
use crate::wss::{connect_tcp_verified_addrs, normalize_and_validate_ws_url, resolve_ws_addrs};

const RAW_TCP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// Per-write stall timeout for `Channel::Control` (`8s`).
const RAW_TCP_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
/// Per-write stall timeout for `Channel::Media` (`12s`, matching RustDesk `SEND_TIMEOUT_VIDEO`).
const RAW_TCP_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);
/// Initial record buffer allocation cap (grows progressively as bytes actually arrive).
const INITIAL_RECORD_BUF_CAP: usize = 64 * 1024;
const RECORD_READ_CHUNK_BYTES: usize = 16 * 1024;

/// Writes `[u32 BE len][payload]` via vectored `IoSlice` without allocating a contiguous copy.
pub(crate) async fn write_length_prefixed_vectored<W>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), TransportError>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_WIRE_RECORD_LEN {
        return Err(ProtoError::OversizedPayload {
            len: payload.len(),
            max: MAX_WIRE_RECORD_LEN,
        }
        .into());
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::OversizedPayload {
        len: payload.len(),
        max: MAX_WIRE_RECORD_LEN,
    })?;
    let hdr = len_u32.to_be_bytes();
    let total = 4 + payload.len();
    let mut written = 0usize;
    while written < total {
        if written < 4 {
            let bufs = [IoSlice::new(&hdr[written..]), IoSlice::new(payload)];
            let n = writer.write_vectored(&bufs).await?;
            if n == 0 {
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write length-prefixed record",
                )));
            }
            written += n;
        } else {
            writer.write_all(&payload[written - 4..]).await?;
            break;
        }
    }
    Ok(())
}

pub(crate) fn configure_raw_tcp_client_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    // Leave OS TCP SO_SNDBUF / SO_RCVBUF autotuning enabled; pinning 1 MiB disables autotuning
    // and builds multi-second kernel bufferbloat on congested cross-border links.
    let sock = SockRef::from(stream);
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "android", target_os = "macos")),
        allow(unused_mut)
    )]
    let mut keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        keepalive = keepalive.with_retries(3);
    }
    let _ = sock.set_tcp_keepalive(&keepalive);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::io::AsRawFd;
        let fd = stream.as_raw_fd();
        let lowat: libc::c_int = 32 * 1024;
        let user_timeout_ms: libc::c_uint = 10_000;
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                (&lowat as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                (&user_timeout_ms as *const libc::c_uint).cast(),
                std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
            );
        }
    }
}

/// Cancellation-safe progressive `[u32 BE len][body]` reader over a raw TCP half-stream.
/// Allocates a small initial buffer and grows only as actual bytes arrive from the network.
pub(crate) struct TcpRecvState {
    stream: OwnedReadHalf,
    max_record_len: usize,
    len_buf: [u8; 4],
    len_pos: usize,
    target_len: Option<usize>,
    body_buf: Vec<u8>,
}

impl TcpRecvState {
    pub(crate) fn new_with_max(stream: OwnedReadHalf, max_record_len: usize) -> Self {
        Self {
            stream,
            max_record_len,
            len_buf: [0u8; 4],
            len_pos: 0,
            target_len: None,
            body_buf: Vec::new(),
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
            if len > self.max_record_len {
                self.len_pos = 0;
                return Err(ProtoError::OversizedPayload {
                    len,
                    max: self.max_record_len,
                }
                .into());
            }
            self.target_len = Some(len);
            self.body_buf = if len > 0 {
                Vec::with_capacity(len.min(INITIAL_RECORD_BUF_CAP))
            } else {
                Vec::new()
            };
        }

        let len = self.target_len.unwrap_or(0);
        struct TruncateOnDrop<'a> {
            buf: &'a mut Vec<u8>,
            len: usize,
        }
        impl Drop for TruncateOnDrop<'_> {
            fn drop(&mut self) {
                self.buf.truncate(self.len);
            }
        }
        while self.body_buf.len() < len {
            let cur = self.body_buf.len();
            let remaining = len - cur;
            let step = remaining.min(RECORD_READ_CHUNK_BYTES);
            self.body_buf.resize(cur + step, 0);
            let mut guard = TruncateOnDrop {
                buf: &mut self.body_buf,
                len: cur,
            };
            match self.stream.read(&mut guard.buf[cur..cur + step]).await {
                Ok(0) => return Err(TransportError::Closed),
                Ok(n) => guard.len = cur + n,
                Err(e) => return Err(TransportError::Io(e)),
            }
        }

        let out = std::mem::take(&mut self.body_buf);
        self.len_pos = 0;
        self.target_len = None;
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

async fn read_raw_server_proof(stream: &mut TcpStream) -> Result<RawTcpServerProof, TransportError> {
    let mut buf = [0u8; RAW_TCP_SERVER_PROOF_LEN];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|_| TransportError::Closed)?;
    Ok(RawTcpServerProof::decode(&buf)?)
}

async fn dial_and_register_raw_tcp(
    url: &Url,
    config: &TransportConnectConfig,
    channel: Channel,
    conn_id: u64,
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

        let mut client_nonce = [0u8; 16];
        OsRng.fill_bytes(&mut client_nonce);

        let pkt = RawTcpRegisterPacket::new_signed(
            config.role,
            channel,
            conn_id,
            &config.room_id,
            &config.endpoint.relay_token,
            &challenge.nonce,
            client_nonce,
        )?;
        let encoded = pkt.encode()?;
        tcp.write_all(&encoded).await?;

        let reply = read_raw_relay_reply(&mut tcp).await?;
        if reply.status == RelayStatus::AuthRejected {
            return Err(TransportError::RelayAuthRejected {
                reason: reply.reason,
            });
        }
        let valid_status = match channel {
            Channel::Control => matches!(
                reply.status,
                RelayStatus::PeerPaired | RelayStatus::RegisteredWaiting
            ),
            Channel::Media => matches!(
                reply.status,
                RelayStatus::MediaBound | RelayStatus::RegisteredWaiting
            ),
        };
        if !valid_status {
            return Err(TransportError::UnexpectedRelayStatus {
                status: reply.status,
                reason: reply.reason,
            });
        }
        // Strictly verify mutual HMAC-SHA256 server proof (`RPS1`) proving the remote server
        // actually holds `relay_token` and authenticating `(server_nonce, client_nonce, role,
        // channel, conn_id, room_id, reply.status, reply.reason)`.
        let proof = read_raw_server_proof(&mut tcp).await?;
        if !proof.verify(
            &config.endpoint.relay_token,
            &challenge.nonce,
            &client_nonce,
            config.role,
            channel,
            conn_id,
            &config.room_id,
            &reply,
        ) {
            return Err(ProtoError::InvalidMac.into());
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
    initial_peer_conn_id: Option<u64>,
    media_conn_id_override: AtomicU64,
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
            dial_and_register_raw_tcp(&url, &config, Channel::Control, config.conn_id, timeout)
                .await?;
        let supports_keepalive = reply.supports_raw_tcp_keepalive();
        let initial_peer_conn_id = reply.peer_conn_id();

        let (read_half, write_half) = tcp.into_split();
        let (ctrl_closed_tx, _ctrl_closed_rx) = watch::channel(false);
        let (media_closed_tx, _media_closed_rx) = watch::channel(true);
        let (media_cancel_tx, _media_cancel_rx) = watch::channel(0u64);

        Ok(Self {
            url,
            config,
            initial_control_status: reply.status,
            initial_peer_conn_id,
            media_conn_id_override: AtomicU64::new(initial_peer_conn_id.unwrap_or(0)),
            reflected_public_addr: challenge.reflected_addr,
            supports_keepalive,
            ctrl_tx: Mutex::new(Some(write_half)),
            ctrl_rx: Mutex::new(Some(TcpRecvState::new_with_max(
                read_half,
                MAX_CONTROL_WIRE_RECORD_LEN,
            ))),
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

    fn initial_peer_conn_id(&self) -> Option<u64> {
        self.initial_peer_conn_id
    }

    fn set_media_conn_id(&self, conn_id: u64) {
        if conn_id != 0 {
            self.media_conn_id_override.store(conn_id, Ordering::Release);
        }
    }

    fn is_media_open(&self) -> bool {
        self.media_open.load(Ordering::Acquire)
    }

    async fn send(&self, channel: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
        let max_len = match channel {
            Channel::Control => MAX_CONTROL_WIRE_RECORD_LEN,
            Channel::Media => MAX_WIRE_RECORD_LEN,
        };
        if record.len() > max_len {
            return Err(ProtoError::OversizedPayload {
                len: record.len(),
                max: max_len,
            }
            .into());
        }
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
        let guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(closed_err()),
            g = tx_mutex.lock() => g,
        };
        if *closed_rx.borrow() || guard.is_none() {
            return Err(closed_err());
        }

        let started = Instant::now();
        let (write_timeout, stage) = match channel {
            Channel::Control => (RAW_TCP_CONTROL_WRITE_TIMEOUT, "raw_tcp_control_write"),
            Channel::Media => (RAW_TCP_MEDIA_WRITE_TIMEOUT, "raw_tcp_media_write"),
        };
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            drop(taken);
            if channel == Channel::Media {
                self.media_open.store(false, Ordering::Release);
            }
            let _ = closed_tx.send(true);
        });
        let write_half = active_guard.get_mut().ok_or_else(closed_err)?;
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(closed_err()),
            timed = tokio::time::timeout(write_timeout, write_length_prefixed_vectored(write_half, record)) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(TransportError::Timeout {
                        stage,
                        timeout_ms: write_timeout.as_millis() as u64,
                    }),
                }
            }
        };
        if let Err(err) = write_outcome {
            drop(active_guard);
            return Err(err);
        }
        active_guard.disarm();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        let (rx_mutex, closed_tx) = match channel {
            Channel::Control => (&self.ctrl_rx, &self.ctrl_closed_tx),
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                (&self.media_rx, &self.media_closed_tx)
            }
        };
        let mut closed_rx = closed_tx.subscribe();
        let closed_err = || match channel {
            Channel::Control => TransportError::Closed,
            Channel::Media => TransportError::MediaNotOpen,
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let mut guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(closed_err()),
            g = rx_mutex.lock() => g,
        };
        if *closed_rx.borrow() {
            return Err(closed_err());
        }
        let state = guard.as_mut().ok_or_else(closed_err)?;

        let buf = loop {
            let rec = tokio::select! {
                biased;
                _ = wait_watch_true(&mut closed_rx) => return Err(closed_err()),
                r = state.read_record() => match r {
                    Ok(rec) => rec,
                    Err(err) => {
                        if channel == Channel::Media {
                            *guard = None;
                            self.media_open.store(false, Ordering::Release);
                            let _ = self.media_closed_tx.send(true);
                        }
                        return Err(err);
                    }
                },
            };
            if rec.is_empty() && channel == Channel::Control {
                // Ignore any 0-byte keepalive record on Control.
                continue;
            }
            break rec;
        };

        if buf.len() > MAX_WIRE_RECORD_LEN {
            if channel == Channel::Media {
                *guard = None;
                self.media_open.store(false, Ordering::Release);
                let _ = self.media_closed_tx.send(true);
            }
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
            *guard = None;
            self.media_open.store(false, Ordering::Release);
            let _ = self.media_closed_tx.send(true);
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
            return Err(TransportError::MediaAlreadyOpen);
        }

        let start_epoch = self.media_epoch.load(Ordering::Acquire);
        let mut ctrl_closed_rx = self.ctrl_closed_tx.subscribe();
        let mut cancel_rx = self.media_cancel_tx.subscribe();

        let dial_timeout = Duration::from_millis(self.config.wss_connect_timeout_ms.clamp(2_000, 10_000));
        let override_cid = self.media_conn_id_override.load(Ordering::Acquire);
        let eff_conn_id = if override_cid != 0 {
            override_cid
        } else {
            self.config.conn_id
        };
        let dial_res = tokio::select! {
            biased;
            _ = wait_watch_true(&mut ctrl_closed_rx) => return Err(TransportError::Closed),
            _ = wait_epoch_changed(&mut cancel_rx, start_epoch) => return Err(TransportError::MediaNotOpen),
            res = dial_and_register_raw_tcp(&self.url, &self.config, Channel::Media, eff_conn_id, dial_timeout) => res,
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
        *self.media_rx.lock().await = Some(TcpRecvState::new_with_max(
            read_half,
            MAX_WIRE_RECORD_LEN,
        ));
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
            let _ = tokio::time::timeout(Duration::from_millis(100), tx.shutdown()).await;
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
        let guard = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::Closed),
            g = self.ctrl_tx.lock() => g,
        };
        if *closed_rx.borrow() || guard.is_none() {
            return Err(TransportError::Closed);
        }
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            drop(taken);
            let _ = self.ctrl_closed_tx.send(true);
        });
        let write_half = active_guard.get_mut().ok_or(TransportError::Closed)?;
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(TransportError::Closed),
            timed = tokio::time::timeout(RAW_TCP_CONTROL_WRITE_TIMEOUT, write_half.write_all(&[0u8; 4])) => {
                match timed {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(TransportError::Io(e)),
                    Err(_) => Err(TransportError::Timeout {
                        stage: "raw_tcp_keepalive_write",
                        timeout_ms: RAW_TCP_CONTROL_WRITE_TIMEOUT.as_millis() as u64,
                    }),
                }
            }
        };
        if let Err(err) = write_outcome {
            drop(active_guard);
            return Err(err);
        }
        active_guard.disarm();
        Ok(())
    }

    async fn close(&self) -> Result<(), TransportError> {
        let _ = self.ctrl_closed_tx.send(true);
        // Close Control first so relay-server tears down the paired session promptly before Media FIN.
        let old_tx = self.ctrl_tx.lock().await.take();
        let old_rx = self.ctrl_rx.lock().await.take();
        if let Some(mut tx) = old_tx {
            let _ = tokio::time::timeout(Duration::from_millis(100), tx.shutdown()).await;
        }
        drop(old_rx);
        let _ = self.close_media().await;
        Ok(())
    }
}
