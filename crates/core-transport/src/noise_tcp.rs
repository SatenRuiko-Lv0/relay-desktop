//! Single-port zero-certificate `Noise-IKpsk2` 0-RTT TCP client transport & directory channel.
//!
//! Runs over the exact same port (`9444/tcp`) and `rp-key://v1/...` secret as `NoiseUdpTransport`:
//! - Handshake: `[u16 BE len][PKT_INIT_0RTT (0x10)]` -> `[u16 BE len][PKT_INIT_RESP (0x11)]`
//! - Control / Directory post-auth: `[u32 BE len][PKT_DATA (0x12)]` with split `NoiseTxCipher` /
//!   `NoiseRxCipher` carrying `NOISE_INNER_REL_DATA`, `NOISE_INNER_KEEPALIVE`, `NOISE_INNER_CLOSE`
//! - Media: dedicated TCP socket authenticated in `0x10`, carrying zero-overhead `[u32 BE len][Mode B record]`
//!   for Linux `splice(2)` zero-copy forwarding on `relay-server`

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use core_proto::{
    initiate_0rtt, random_session_id, Channel, NoiseDataCipher, NoiseRxCipher, NoiseTxCipher,
    ProtoError, RelayEndpointConfig, RelayRegisterPacket, RelayRegisterPayload, RelayReply,
    RelayStatus, MAX_CONTROL_WIRE_RECORD_LEN, MAX_WIRE_RECORD_LEN, NOISE_DIR_EARLY_PREFIX,
    NOISE_INIT_MAX_EARLY_PAYLOAD, NOISE_INNER_CLOSE, NOISE_INNER_KEEPALIVE, NOISE_INNER_REL_DATA,
    RELAY_REPLY_MAGIC,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinSet;

use crate::error::TransportError;
use crate::noise_udp::{extract_noise_key_and_addr, resolve_noise_addrs, unix_now_ms};
use crate::tcp_relay::{configure_raw_tcp_client_socket, write_length_prefixed_vectored, TcpRecvState};
use crate::traits::{
    wait_epoch_changed, wait_watch_true, ActiveWriteGuard, SendMetrics, StallMetrics, StallTracker,
    Transport, TransportConnectConfig, TransportKind, TransportMessage,
};

const NOISE_TCP_ADDR_STAGGER: Duration = Duration::from_millis(120);
const NOISE_TCP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const NOISE_TCP_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);
const NOISE_TCP_MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(12);
const NOISE_TCP_INIT_RESP_MAX_LEN: usize = 512 * 1024 + 256;
const NOISE_TCP_DATA_OVERHEAD: usize = 64;
const NOISE_TCP_DIR_MAX_MSG_LEN: usize = 512 * 1024 + 64;

async fn write_u16_framed(stream: &mut TcpStream, payload: &[u8]) -> Result<(), TransportError> {
    let len = u16::try_from(payload.len())
        .map_err(|_| ProtoError::OversizedPayload {
            len: payload.len(),
            max: u16::MAX as usize,
        })?;
    let mut buf = Vec::with_capacity(2 + payload.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
    stream.write_all(&buf).await?;
    Ok(())
}

async fn read_u16_framed(stream: &mut TcpStream, max_len: usize) -> Result<Vec<u8>, TransportError> {
    let mut len_buf = [0u8; 2];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|_| TransportError::Closed)?;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len == 0 || len > max_len {
        return Err(ProtoError::OversizedPayload { len, max: max_len }.into());
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|_| TransportError::Closed)?;
    Ok(buf)
}

async fn connect_tcp_happy_eyeballs(addrs: &[SocketAddr]) -> Result<TcpStream, TransportError> {
    if addrs.len() == 1 {
        let tcp = TcpStream::connect(addrs[0]).await?;
        configure_raw_tcp_client_socket(&tcp);
        return Ok(tcp);
    }
    let mut join_set: JoinSet<Result<TcpStream, TransportError>> = JoinSet::new();
    let mut last_err: Option<TransportError> = None;

    for (idx, &remote) in addrs.iter().enumerate() {
        join_set.spawn(async move {
            let tcp = TcpStream::connect(remote).await?;
            configure_raw_tcp_client_socket(&tcp);
            Ok(tcp)
        });
        if idx + 1 < addrs.len() {
            let stagger = tokio::time::sleep(NOISE_TCP_ADDR_STAGGER);
            tokio::pin!(stagger);
            tokio::select! {
                biased;
                joined = join_set.join_next() => {
                    match joined {
                        Some(Ok(Ok(tcp))) => {
                            join_set.abort_all();
                            return Ok(tcp);
                        }
                        Some(Ok(Err(e))) => last_err = Some(e),
                        Some(Err(e)) => last_err = Some(TransportError::Io(std::io::Error::other(e.to_string()))),
                        None => {}
                    }
                }
                _ = &mut stagger => {}
            }
        }
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(tcp)) => {
                join_set.abort_all();
                return Ok(tcp);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(e) => last_err = Some(TransportError::Io(std::io::Error::other(e.to_string()))),
        }
    }

    Err(last_err.unwrap_or_else(|| TransportError::Io(std::io::Error::other("no TCP address reachable"))))
}

struct NoiseTcpHandshakeOutcome {
    stream: TcpStream,
    tx: NoiseTxCipher,
    rx: NoiseRxCipher,
    early_resp: Vec<u8>,
}

async fn dial_noise_tcp_0rtt(
    endpoint: &RelayEndpointConfig,
    early_payload: &[u8],
    stage: &'static str,
    timeout: Duration,
) -> Result<NoiseTcpHandshakeOutcome, TransportError> {
    let (addr_str, server_pub, psk) = extract_noise_key_and_addr(endpoint)?;
    let addrs = resolve_noise_addrs(&addr_str).await?;
    if early_payload.len() > NOISE_INIT_MAX_EARLY_PAYLOAD {
        return Err(ProtoError::OversizedPayload {
            len: early_payload.len(),
            max: NOISE_INIT_MAX_EARLY_PAYLOAD,
        }
        .into());
    }

    tokio::time::timeout(timeout, async {
        let mut stream = connect_tcp_happy_eyeballs(&addrs).await?;
        let (pending, init_pkt) = initiate_0rtt(
            &server_pub,
            &psk,
            random_session_id(),
            unix_now_ms(),
            early_payload,
        )?;
        write_u16_framed(&mut stream, &init_pkt).await?;
        let resp_pkt = read_u16_framed(&mut stream, (u16::MAX as usize).min(NOISE_TCP_INIT_RESP_MAX_LEN)).await?;
        let (keys, _srv_ts, early_resp) = pending.complete_handshake(&resp_pkt)?;
        let (tx, rx) = NoiseDataCipher::new(keys).into_split();
        Ok(NoiseTcpHandshakeOutcome {
            stream,
            tx,
            rx,
            early_resp,
        })
    })
    .await
    .map_err(|_| TransportError::Timeout {
        stage,
        timeout_ms: timeout.as_millis() as u64,
    })?
}

struct NoiseTcpCtrlTx {
    writer: OwnedWriteHalf,
    cipher: NoiseTxCipher,
    scratch: Vec<u8>,
}

struct NoiseTcpCtrlRx {
    reader: TcpRecvState,
    cipher: NoiseRxCipher,
}

/// Zero-certificate `Noise-IKpsk2` 0-RTT TCP dual-channel transport multiplexed on port 9444.
pub struct NoiseTcpTransport {
    config: TransportConnectConfig,
    initial_control_status: RelayStatus,
    initial_peer_conn_id: Option<u64>,
    media_conn_id_override: AtomicU64,
    ctrl_tx: Mutex<Option<NoiseTcpCtrlTx>>,
    ctrl_rx: Mutex<Option<NoiseTcpCtrlRx>>,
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

impl NoiseTcpTransport {
    /// Connects `Channel::Control` over zero-cert `Noise-IKpsk2` 0-RTT TCP with default timeout.
    pub async fn connect_control(config: TransportConnectConfig) -> Result<Self, TransportError> {
        Self::connect_control_with_timeout(config, NOISE_TCP_HANDSHAKE_TIMEOUT).await
    }

    /// Connects `Channel::Control` over zero-cert `Noise-IKpsk2` 0-RTT TCP with explicit timeout.
    pub async fn connect_control_with_timeout(
        config: TransportConnectConfig,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        let reg = RelayRegisterPacket {
            role: config.role,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: config.room_id.clone(),
                relay_token: config.endpoint.relay_token.clone(),
                conn_id: config.conn_id,
            },
        };
        let reg_bytes = reg.encode()?;
        let outcome = dial_noise_tcp_0rtt(
            &config.endpoint,
            &reg_bytes,
            "noise_tcp_control_handshake",
            timeout,
        )
        .await?;
        if outcome.early_resp.is_empty() {
            return Err(TransportError::Closed);
        }
        let reply = RelayReply::decode(&outcome.early_resp)?;
        match reply.status {
            RelayStatus::AuthRejected => {
                return Err(TransportError::RelayAuthRejected {
                    reason: reply.reason,
                });
            }
            RelayStatus::PeerPaired | RelayStatus::RegisteredWaiting => {}
            other => {
                return Err(TransportError::UnexpectedRelayStatus {
                    status: other,
                    reason: reply.reason,
                });
            }
        }
        let initial_peer_conn_id = reply.peer_conn_id();
        let (read_half, write_half) = outcome.stream.into_split();
        let (ctrl_closed_tx, _ctrl_closed_rx) = watch::channel(false);
        let (media_closed_tx, _media_closed_rx) = watch::channel(true);
        let (media_cancel_tx, _media_cancel_rx) = watch::channel(0u64);

        Ok(Self {
            config,
            initial_control_status: reply.status,
            initial_peer_conn_id,
            media_conn_id_override: AtomicU64::new(initial_peer_conn_id.unwrap_or(0)),
            ctrl_tx: Mutex::new(Some(NoiseTcpCtrlTx {
                writer: write_half,
                cipher: outcome.tx,
                scratch: Vec::with_capacity(4096),
            })),
            ctrl_rx: Mutex::new(Some(NoiseTcpCtrlRx {
                reader: TcpRecvState::new_with_max(
                    read_half,
                    MAX_CONTROL_WIRE_RECORD_LEN + NOISE_TCP_DATA_OVERHEAD,
                ),
                cipher: outcome.rx,
            })),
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

    async fn send_ctrl_inner(
        &self,
        inner_type: u8,
        payload: &[u8],
        stage: &'static str,
    ) -> Result<SendMetrics, TransportError> {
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
        let started = Instant::now();
        let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
            drop(taken);
            let _ = self.ctrl_closed_tx.send(true);
        });
        let state = active_guard.get_mut().ok_or(TransportError::Closed)?;
        if let Err(e) = state
            .cipher
            .encrypt_packet_into(inner_type, payload, &mut state.scratch)
        {
            drop(active_guard);
            return Err(e.into());
        }
        let write_outcome: Result<(), TransportError> = tokio::select! {
            biased;
            _ = wait_watch_true(&mut closed_rx) => Err(TransportError::Closed),
            timed = tokio::time::timeout(
                NOISE_TCP_CONTROL_WRITE_TIMEOUT,
                write_length_prefixed_vectored(&mut state.writer, &state.scratch),
            ) => match timed {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(TransportError::Timeout {
                    stage,
                    timeout_ms: NOISE_TCP_CONTROL_WRITE_TIMEOUT.as_millis() as u64,
                }),
            }
        };
        if let Err(err) = write_outcome {
            drop(active_guard);
            return Err(err);
        }
        active_guard.disarm();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.ctrl_stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }
}

#[async_trait]
impl Transport for NoiseTcpTransport {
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
        match channel {
            Channel::Control => {
                if record.len() > MAX_CONTROL_WIRE_RECORD_LEN {
                    return Err(ProtoError::OversizedPayload {
                        len: record.len(),
                        max: MAX_CONTROL_WIRE_RECORD_LEN,
                    }
                    .into());
                }
                self.send_ctrl_inner(NOISE_INNER_REL_DATA, record, "noise_tcp_control_write")
                    .await
            }
            Channel::Media => {
                if record.len() > MAX_WIRE_RECORD_LEN {
                    return Err(ProtoError::OversizedPayload {
                        len: record.len(),
                        max: MAX_WIRE_RECORD_LEN,
                    }
                    .into());
                }
                let mut closed_rx = self.media_closed_tx.subscribe();
                if *closed_rx.borrow() {
                    return Err(TransportError::MediaNotOpen);
                }
                let guard = tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::MediaNotOpen),
                    g = self.media_tx.lock() => g,
                };
                if *closed_rx.borrow() || guard.is_none() {
                    return Err(TransportError::MediaNotOpen);
                }
                let started = Instant::now();
                let mut active_guard = ActiveWriteGuard::new(guard, |taken| {
                    drop(taken);
                    self.media_open.store(false, Ordering::Release);
                    let _ = self.media_closed_tx.send(true);
                });
                let write_half = active_guard.get_mut().ok_or(TransportError::MediaNotOpen)?;
                let write_outcome: Result<(), TransportError> = tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut closed_rx) => Err(TransportError::MediaNotOpen),
                    timed = tokio::time::timeout(
                        NOISE_TCP_MEDIA_WRITE_TIMEOUT,
                        write_length_prefixed_vectored(write_half, record),
                    ) => match timed {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(TransportError::Timeout {
                            stage: "noise_tcp_media_write",
                            timeout_ms: NOISE_TCP_MEDIA_WRITE_TIMEOUT.as_millis() as u64,
                        }),
                    }
                };
                if let Err(err) = write_outcome {
                    drop(active_guard);
                    return Err(err);
                }
                active_guard.disarm();
                let elapsed_ms = started.elapsed().as_millis() as u64;
                self.media_stall.record(elapsed_ms);
                Ok(SendMetrics {
                    send_stall_ms: elapsed_ms,
                })
            }
        }
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        match channel {
            Channel::Control => {
                let mut closed_rx = self.ctrl_closed_tx.subscribe();
                if *closed_rx.borrow() {
                    return Err(TransportError::Closed);
                }
                let mut guard = tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::Closed),
                    g = self.ctrl_rx.lock() => g,
                };
                if *closed_rx.borrow() {
                    return Err(TransportError::Closed);
                }
                let state = guard.as_mut().ok_or(TransportError::Closed)?;
                loop {
                    let mut raw = tokio::select! {
                        biased;
                        _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::Closed),
                        r = state.reader.read_record() => r?,
                    };
                    let (inner_type, body) = state.cipher.decrypt_packet_in_place(&mut raw, Instant::now())?;
                    match inner_type {
                        NOISE_INNER_REL_DATA => {
                            if body.starts_with(&RELAY_REPLY_MAGIC) {
                                let reply = RelayReply::decode(body)?;
                                return Ok(TransportMessage::RelayNotice(reply));
                            }
                            return Ok(TransportMessage::WireRecord(Bytes::copy_from_slice(body)));
                        }
                        NOISE_INNER_KEEPALIVE => continue,
                        NOISE_INNER_CLOSE => return Err(TransportError::Closed),
                        _ => continue,
                    }
                }
            }
            Channel::Media => {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                let mut closed_rx = self.media_closed_tx.subscribe();
                if *closed_rx.borrow() {
                    return Err(TransportError::MediaNotOpen);
                }
                let mut guard = tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::MediaNotOpen),
                    g = self.media_rx.lock() => g,
                };
                if *closed_rx.borrow() {
                    return Err(TransportError::MediaNotOpen);
                }
                let state = guard.as_mut().ok_or(TransportError::MediaNotOpen)?;
                let buf = tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut closed_rx) => return Err(TransportError::MediaNotOpen),
                    r = state.read_record() => match r {
                        Ok(rec) => rec,
                        Err(err) => {
                            *guard = None;
                            self.media_open.store(false, Ordering::Release);
                            let _ = self.media_closed_tx.send(true);
                            return Err(err);
                        }
                    }
                };
                if buf.len() > MAX_WIRE_RECORD_LEN {
                    *guard = None;
                    self.media_open.store(false, Ordering::Release);
                    let _ = self.media_closed_tx.send(true);
                    return Err(ProtoError::OversizedPayload {
                        len: buf.len(),
                        max: MAX_WIRE_RECORD_LEN,
                    }
                    .into());
                }
                if buf.starts_with(&RELAY_REPLY_MAGIC) {
                    *guard = None;
                    self.media_open.store(false, Ordering::Release);
                    let _ = self.media_closed_tx.send(true);
                    return Err(ProtoError::InvalidMagic.into());
                }
                Ok(TransportMessage::WireRecord(Bytes::from(buf)))
            }
        }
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
        let override_cid = self.media_conn_id_override.load(Ordering::Acquire);
        let eff_conn_id = if override_cid != 0 {
            override_cid
        } else {
            self.config.conn_id
        };
        let reg = RelayRegisterPacket {
            role: self.config.role,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: self.config.room_id.clone(),
                relay_token: self.config.endpoint.relay_token.clone(),
                conn_id: eff_conn_id,
            },
        };
        let reg_bytes = reg.encode()?;

        let outcome = tokio::select! {
            biased;
            _ = wait_watch_true(&mut ctrl_closed_rx) => return Err(TransportError::Closed),
            _ = wait_epoch_changed(&mut cancel_rx, start_epoch) => return Err(TransportError::MediaNotOpen),
            res = dial_noise_tcp_0rtt(
                &self.config.endpoint,
                &reg_bytes,
                "noise_tcp_media_handshake",
                NOISE_TCP_HANDSHAKE_TIMEOUT,
            ) => res,
        }?;

        if outcome.early_resp.is_empty() {
            return Err(TransportError::Closed);
        }
        let reply = RelayReply::decode(&outcome.early_resp)?;
        match reply.status {
            RelayStatus::MediaBound | RelayStatus::RegisteredWaiting | RelayStatus::PeerPaired => {}
            RelayStatus::AuthRejected => {
                return Err(TransportError::RelayAuthRejected {
                    reason: reply.reason,
                });
            }
            other => {
                return Err(TransportError::UnexpectedRelayStatus {
                    status: other,
                    reason: reply.reason,
                });
            }
        }

        if *self.ctrl_closed_tx.borrow() || self.media_epoch.load(Ordering::Acquire) != start_epoch {
            drop(outcome.stream);
            return Err(if *self.ctrl_closed_tx.borrow() {
                TransportError::Closed
            } else {
                TransportError::MediaNotOpen
            });
        }

        let (read_half, write_half) = outcome.stream.into_split();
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
        self.send_ctrl_inner(NOISE_INNER_KEEPALIVE, &[], "noise_tcp_keepalive_write")
            .await
            .map(|_| ())
    }

    async fn close(&self) -> Result<(), TransportError> {
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            self.send_ctrl_inner(NOISE_INNER_CLOSE, &[], "noise_tcp_close_write"),
        )
        .await;
        let _ = self.ctrl_closed_tx.send(true);
        let old_tx = self.ctrl_tx.lock().await.take();
        let old_rx = self.ctrl_rx.lock().await.take();
        if let Some(mut tx) = old_tx {
            let _ = tokio::time::timeout(Duration::from_millis(100), tx.writer.shutdown()).await;
        }
        drop(old_rx);
        let _ = self.close_media().await;
        Ok(())
    }
}

/// Zero-certificate `Noise-IKpsk2` 0-RTT TCP directory channel multiplexed on port 9444.
pub struct NoiseTcpDirectoryChannel {
    tx: OwnedWriteHalf,
    rx: TcpRecvState,
    tx_cipher: NoiseTxCipher,
    rx_cipher: NoiseRxCipher,
    scratch: Vec<u8>,
}

impl NoiseTcpDirectoryChannel {
    /// Executes a single-shot directory RPC (`list_hosts`, `get_geo_policy`, `set_geo_policy`).
    pub async fn request_once_0rtt(
        endpoint: &RelayEndpointConfig,
        req_json: &str,
        timeout: Duration,
    ) -> Result<String, TransportError> {
        let mut early = Vec::with_capacity(NOISE_DIR_EARLY_PREFIX.len() + req_json.len());
        early.extend_from_slice(NOISE_DIR_EARLY_PREFIX);
        early.extend_from_slice(req_json.as_bytes());
        let fits_early = early.len() <= NOISE_INIT_MAX_EARLY_PAYLOAD;
        let mut outcome = dial_noise_tcp_0rtt(
            endpoint,
            if fits_early { &early } else { &[] },
            "noise_tcp_dir_rpc",
            timeout,
        )
        .await?;
        if fits_early && !outcome.early_resp.is_empty() {
            let _ = outcome.stream.shutdown().await;
            return String::from_utf8(outcome.early_resp)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")));
        }
        let mut scratch = Vec::new();
        outcome
            .tx
            .encrypt_packet_into(NOISE_INNER_REL_DATA, &early, &mut scratch)?;
        let (read_half, mut write_half) = outcome.stream.into_split();
        write_length_prefixed_vectored(&mut write_half, &scratch).await?;
        let mut rx_state = TcpRecvState::new_with_max(
            read_half,
            NOISE_TCP_DIR_MAX_MSG_LEN + NOISE_TCP_DATA_OVERHEAD,
        );
        let mut raw = tokio::time::timeout(timeout, rx_state.read_record())
            .await
            .map_err(|_| TransportError::Timeout {
                stage: "noise_tcp_dir_rpc_reply",
                timeout_ms: timeout.as_millis() as u64,
            })??;
        let (_, body) = outcome.rx.decrypt_packet_in_place(&mut raw, Instant::now())?;
        let text = std::str::from_utf8(body)
            .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?
            .to_owned();
        let _ = write_half.shutdown().await;
        Ok(text)
    }

    /// Opens a persistent Noise-TCP directory stream (`announce_host` or `watch_directory`).
    pub async fn connect_stream_0rtt(
        endpoint: &RelayEndpointConfig,
        initial_req_json: &str,
        timeout: Duration,
    ) -> Result<(Self, String), TransportError> {
        let mut early = Vec::with_capacity(NOISE_DIR_EARLY_PREFIX.len() + initial_req_json.len());
        early.extend_from_slice(NOISE_DIR_EARLY_PREFIX);
        early.extend_from_slice(initial_req_json.as_bytes());
        let fits_early = early.len() <= NOISE_INIT_MAX_EARLY_PAYLOAD;
        let mut outcome = dial_noise_tcp_0rtt(
            endpoint,
            if fits_early { &early } else { &[] },
            "noise_tcp_dir_stream",
            timeout,
        )
        .await?;
        let mut scratch = Vec::with_capacity(1024);
        let (read_half, mut write_half) = outcome.stream.into_split();
        let mut rx_state = TcpRecvState::new_with_max(
            read_half,
            NOISE_TCP_DIR_MAX_MSG_LEN + NOISE_TCP_DATA_OVERHEAD,
        );
        let first_reply = if fits_early && !outcome.early_resp.is_empty() {
            String::from_utf8(outcome.early_resp)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?
        } else {
            outcome
                .tx
                .encrypt_packet_into(NOISE_INNER_REL_DATA, &early, &mut scratch)?;
            write_length_prefixed_vectored(&mut write_half, &scratch).await?;
            let mut raw = tokio::time::timeout(timeout, rx_state.read_record())
                .await
                .map_err(|_| TransportError::Timeout {
                    stage: "noise_tcp_dir_stream_reply",
                    timeout_ms: timeout.as_millis() as u64,
                })??;
            let (_, body) = outcome.rx.decrypt_packet_in_place(&mut raw, Instant::now())?;
            std::str::from_utf8(body)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?
                .to_owned()
        };

        Ok((
            Self {
                tx: write_half,
                rx: rx_state,
                tx_cipher: outcome.tx,
                rx_cipher: outcome.rx,
                scratch,
            },
            first_reply,
        ))
    }

    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<(), TransportError> {
        let s = text.into();
        let mut msg = Vec::with_capacity(NOISE_DIR_EARLY_PREFIX.len() + s.len());
        msg.extend_from_slice(NOISE_DIR_EARLY_PREFIX);
        msg.extend_from_slice(s.as_bytes());
        self.tx_cipher
            .encrypt_packet_into(NOISE_INNER_REL_DATA, &msg, &mut self.scratch)?;
        write_length_prefixed_vectored(&mut self.tx, &self.scratch).await
    }

    pub async fn recv_text(&mut self) -> Result<Option<String>, TransportError> {
        loop {
            let mut raw = match self.rx.read_record().await {
                Ok(r) => r,
                Err(TransportError::Closed) => return Ok(None),
                Err(e) => return Err(e),
            };
            let (inner_type, body) = self
                .rx_cipher
                .decrypt_packet_in_place(&mut raw, Instant::now())?;
            match inner_type {
                NOISE_INNER_REL_DATA => {
                    let txt = std::str::from_utf8(body)
                        .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?
                        .to_owned();
                    return Ok(Some(txt));
                }
                NOISE_INNER_KEEPALIVE => continue,
                NOISE_INNER_CLOSE => return Ok(None),
                _ => continue,
            }
        }
    }

    pub async fn close(&mut self) {
        if self
            .tx_cipher
            .encrypt_packet_into(NOISE_INNER_CLOSE, &[], &mut self.scratch)
            .is_ok()
        {
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                write_length_prefixed_vectored(&mut self.tx, &self.scratch),
            )
            .await;
        }
        let _ = tokio::time::timeout(Duration::from_millis(100), self.tx.shutdown()).await;
    }
}
