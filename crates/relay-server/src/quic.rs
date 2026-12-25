use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    Channel, RelayRegisterPacket, RelayReply, RelayStatus, MAX_CONTROL_WIRE_RECORD_LEN,
    MAX_RELAY_REGISTER_LEN, MAX_WIRE_RECORD_LEN, RELAY_REGISTER_HEADER_LEN, RELAY_REPLY_MAGIC,
};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::{watch, Notify};
use tracing::{debug, warn};

use crate::geo::GeoAccessGuard;
use crate::hub::{PeerRegistrationGuard, RelayHub, RelayOutbound};
use crate::tcp_relay::{write_length_prefixed_vectored, AbortOnDrop, WRITER_DRAIN_TIMEOUT};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIC_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BI_STREAMS_PER_QUIC_CONN: usize = 32;
const INITIAL_CONTROL_RECORD_BUF_CAP: usize = 8 * 1024;
const INITIAL_MEDIA_RECORD_BUF_CAP: usize = 64 * 1024;
const RECORD_READ_CHUNK_BYTES: usize = 16 * 1024;

struct QuicConnGuard {
    hub: Arc<RelayHub>,
    quic_conn_id: u64,
}
impl Drop for QuicConnGuard {
    fn drop(&mut self) {
        self.hub.unregister_quic_connection(self.quic_conn_id);
    }
}

/// Private self-hosted STUN request magic multiplexed on the QUIC UDP port.
/// First byte `0x00` has bits 7..6 == 00 (RFC 9443) so it can NEVER collide with QUIC packets.
/// Format: `[0x00, b'R', b'P', b'S'] + txid[8]` (12 bytes).
pub const STUN_REQ_MAGIC: [u8; 4] = [0x00, b'R', b'P', b'S'];

/// Private self-hosted STUN response magic.
/// Format: `[0x01, b'R', b'P', b'S'] + txid[8] + family(4|6) + ip(4|16) + port_be(2)`.
pub const STUN_RESP_MAGIC: [u8; 4] = [0x01, b'R', b'P', b'S'];

const STUN_REQ_LEN: usize = 12;

fn encode_stun_reply(txid: &[u8], peer: SocketAddr) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&STUN_RESP_MAGIC);
    out.extend_from_slice(txid);
    match peer.ip() {
        IpAddr::V4(v4) => {
            out.push(4);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                out.push(4);
                out.extend_from_slice(&v4.octets());
            } else {
                out.push(6);
                out.extend_from_slice(&v6.octets());
            }
        }
    }
    out.extend_from_slice(&peer.port().to_be_bytes());
    out
}

/// Multiplexes private self-hosted STUN reflection packets (`STUN_REQ_MAGIC`) alongside QUIC
/// traffic on the exact same UDP port so zero extra VPS firewall ports are needed.
struct StunMuxUdpSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    geo_guard: Arc<GeoAccessGuard>,
}

impl std::fmt::Debug for StunMuxUdpSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StunMuxUdpSocket")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl StunMuxUdpSocket {
    fn handle_stun_request(&self, slice: &[u8], peer: SocketAddr, dst_ip: Option<IpAddr>) {
        if !self.geo_guard.is_allowed(peer.ip()) {
            debug!(%peer, "silently dropping private STUN probe blocked by GeoIP policy");
            return;
        }
        let reply = encode_stun_reply(&slice[4..12], peer);
        let res = self.inner.try_send(&Transmit {
            destination: peer,
            ecn: None,
            contents: &reply,
            segment_size: None,
            src_ip: dst_ip,
        });
        if res.is_err() && dst_ip.is_some() {
            let _ = self.inner.try_send(&Transmit {
                destination: peer,
                ecn: None,
                contents: &reply,
                segment_size: None,
                src_ip: None,
            });
        }
    }
}

impl AsyncUdpSocket for StunMuxUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Arc::clone(&self.inner).create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut TaskContext,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let count = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            let mut write_idx = 0usize;
            for i in 0..count {
                let pkt_len = meta[i].len.min(bufs[i].len());
                let drop_pkt = {
                    let peer = meta[i].addr;
                    let slice = &bufs[i][..pkt_len];
                    if !self.geo_guard.is_allowed(peer.ip()) {
                        debug!(%peer, "silently dropping UDP packet blocked by GeoIP policy");
                        true
                    } else if slice.len() == STUN_REQ_LEN && slice[0..4] == STUN_REQ_MAGIC {
                        self.handle_stun_request(slice, peer, meta[i].dst_ip);
                        true
                    } else {
                        false
                    }
                };
                if !drop_pkt {
                    if write_idx != i {
                        let (left, right) = bufs.split_at_mut(i);
                        let copy_len = pkt_len.min(left[write_idx].len());
                        left[write_idx][..copy_len].copy_from_slice(&right[0][..copy_len]);
                        meta[write_idx] = meta[i];
                        meta[write_idx].len = copy_len;
                    }
                    write_idx += 1;
                }
            }
            if write_idx > 0 {
                return Poll::Ready(Ok(write_idx));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// Binds a QUIC server `quinn::Endpoint` whose UDP socket also reflects private STUN probes
/// (`STUN_REQ_MAGIC` -> `STUN_RESP_MAGIC`) with zero extra VPS ports, respecting `geo_guard`.
pub fn bind_quic_endpoint_with_stun(
    server_cfg: quinn::ServerConfig,
    listen_addr: SocketAddr,
    geo_guard: Arc<GeoAccessGuard>,
) -> Result<quinn::Endpoint> {
    let std_sock = std::net::UdpSocket::bind(listen_addr)
        .with_context(|| format!("failed to bind quic_listen {listen_addr}"))?;
    bind_quic_endpoint_from_std_socket(server_cfg, std_sock, listen_addr, geo_guard)
}

/// Binds a companion IPv6-only (`IPV6_V6ONLY`) QUIC + STUN endpoint on `[::]:port` when the
/// primary `quic_listen` bound wildcard IPv4 (`0.0.0.0:port`). Returns `None` gracefully on
/// IPv4-only hosts.
pub fn bind_companion_ipv6_quic_endpoint_with_stun(
    server_cfg: quinn::ServerConfig,
    port: u16,
    geo_guard: Arc<GeoAccessGuard>,
) -> Option<quinn::Endpoint> {
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    if sock.set_only_v6(true).is_err() {
        return None;
    }
    if sock.set_nonblocking(true).is_err() {
        return None;
    }
    if sock.bind(&v6_addr.into()).is_err() {
        return None;
    }
    let std_sock: std::net::UdpSocket = sock.into();
    bind_quic_endpoint_from_std_socket(server_cfg, std_sock, v6_addr, geo_guard).ok()
}

fn tune_server_udp_buffers(sock: &std::net::UdpSocket) {
    let sock_ref = socket2::SockRef::from(sock);
    for size in [4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024] {
        if sock_ref.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024] {
        if sock_ref.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
}

fn bind_quic_endpoint_from_std_socket(
    server_cfg: quinn::ServerConfig,
    std_sock: std::net::UdpSocket,
    label_addr: SocketAddr,
    geo_guard: Arc<GeoAccessGuard>,
) -> Result<quinn::Endpoint> {
    tune_server_udp_buffers(&std_sock);
    let runtime = quinn::default_runtime()
        .ok_or_else(|| anyhow::anyhow!("no active tokio runtime for QUIC endpoint"))?;
    let wrapped = runtime
        .wrap_udp_socket(std_sock)
        .with_context(|| format!("failed to wrap quic UDP socket {label_addr}"))?;
    let mux = Arc::new(StunMuxUdpSocket {
        inner: wrapped,
        geo_guard,
    });
    let mut ep_cfg = quinn::EndpointConfig::default();
    ep_cfg.grease_quic_bit(false);
    quinn::Endpoint::new_with_abstract_socket(ep_cfg, Some(server_cfg), mux, runtime)
        .with_context(|| format!("failed to create QUIC+STUN endpoint on {label_addr}"))
}

pub async fn run_quic_listener(
    endpoint: quinn::Endpoint,
    hub: Arc<RelayHub>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    endpoint.close(0u32.into(), b"server_shutdown");
                    break;
                }
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break;
                };
                let peer_ip = incoming.remote_address().ip();
                if !hub.geo_guard().is_allowed(peer_ip) {
                    debug!(peer = %incoming.remote_address(), "silently ignoring quic connection blocked by GeoIP policy");
                    incoming.ignore();
                    continue;
                }
                let Some(conn_permit) = hub.try_acquire_connection(peer_ip) else {
                    debug!(peer = %incoming.remote_address(), "refusing quic connection due to concurrency or rate limit");
                    incoming.refuse();
                    continue;
                };
                let hub = Arc::clone(&hub);
                tokio::spawn(async move {
                    let _permit = conn_permit;
                    let connecting = match incoming.accept() {
                        Ok(c) => c,
                        Err(err) => {
                            debug!(error = %err, "quic incoming accept failed");
                            return;
                        }
                    };
                    let (conn, hs_done_rx) = match connecting.into_0rtt() {
                        Ok((conn, zero_rtt_accepted)) => {
                            let (tx, rx) = watch::channel(false);
                            tokio::spawn(async move {
                                let _ = zero_rtt_accepted.await;
                                let _ = tx.send(true);
                            });
                            (conn, rx)
                        }
                        Err(connecting) => {
                            match tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting).await {
                                Ok(Ok(conn)) => {
                                    let (_tx, rx) = watch::channel(true);
                                    (conn, rx)
                                }
                                Ok(Err(err)) => {
                                    debug!(error = %err, "quic incoming handshake failed");
                                    return;
                                }
                                Err(_) => {
                                    debug!(%peer_ip, "quic incoming handshake timed out");
                                    return;
                                }
                            }
                        }
                    };
                    let (conn_id, dgram_peer_rx) = hub.register_quic_connection(conn.clone());
                    let _quic_guard = QuicConnGuard {
                        hub: Arc::clone(&hub),
                        quic_conn_id: conn_id,
                    };
                    handle_quic_connection(conn, peer_ip, Arc::clone(&hub), conn_id, dgram_peer_rx, hs_done_rx).await;
                });
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct QuicAuthSignal {
    authenticated: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl QuicAuthSignal {
    fn new() -> Self {
        Self {
            authenticated: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    fn is_authenticated(&self) -> bool {
        self.authenticated.load(Ordering::Acquire)
    }

    fn mark_authenticated(&self) {
        self.authenticated.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

struct ActiveStreamGuard(Arc<AtomicUsize>);
impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn handle_quic_connection(
    conn: quinn::Connection,
    peer_ip: IpAddr,
    hub: Arc<RelayHub>,
    quic_conn_id: u64,
    mut dgram_peer_rx: watch::Receiver<Option<quinn::Connection>>,
    hs_done_rx: watch::Receiver<bool>,
) {
    let remote = conn.remote_address();
    let auth = QuicAuthSignal::new();
    let auth_deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let active_streams = Arc::new(AtomicUsize::new(0));

    // Zero-copy RFC 9221 unreliable UDP datagram relay forwarder (active strictly post-auth,
    // zero global peer map lock via per-connection watch channel).
    let dgram_conn = conn.clone();
    let dgram_hub = Arc::clone(&hub);
    let dgram_auth = auth.clone();
    let _dgram_forwarder = AbortOnDrop::new(tokio::spawn(async move {
        let mut peer_conn: Option<quinn::Connection> = dgram_peer_rx.borrow().clone();
        loop {
            tokio::select! {
                biased;
                ch = dgram_peer_rx.changed() => {
                    if ch.is_err() {
                        break;
                    }
                    peer_conn = dgram_peer_rx.borrow().clone();
                }
                res = dgram_conn.read_datagram() => {
                    let dgram = match res {
                        Ok(b) => b,
                        Err(_) => break,
                    };
                    if !dgram_auth.is_authenticated() {
                        continue;
                    }
                    if let Some(ref pc) = peer_conn {
                        let len = dgram.len();
                        if pc.send_datagram(dgram).is_ok() {
                            dgram_hub.record_bytes_relayed(len);
                        }
                    }
                }
            }
        }
    }));

    loop {
        let accepted = if auth.is_authenticated() {
            conn.accept_bi().await
        } else {
            let notified = auth.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if auth.is_authenticated() {
                continue;
            }
            tokio::select! {
                biased;
                _ = &mut notified => continue,
                res = tokio::time::timeout_at(auth_deadline, conn.accept_bi()) => {
                    match res {
                        Ok(acc) => acc,
                        Err(_) => {
                            if auth.is_authenticated() {
                                continue;
                            }
                            hub.record_rejected_auth_for_ip(peer_ip);
                            conn.close(0u32.into(), b"handshake_timeout");
                            break;
                        }
                    }
                }
            }
        };

        match accepted {
            Ok((send, recv)) => {
                let next_active = active_streams.fetch_add(1, Ordering::AcqRel) + 1;
                let stream_guard = ActiveStreamGuard(Arc::clone(&active_streams));
                if (!auth.is_authenticated() && next_active > 2)
                    || next_active > MAX_BI_STREAMS_PER_QUIC_CONN
                {
                    drop(stream_guard);
                    hub.record_rejected_auth_for_ip(peer_ip);
                    conn.close(0u32.into(), b"too_many_streams");
                    break;
                }
                let hub = Arc::clone(&hub);
                let conn_clone = conn.clone();
                let auth_clone = auth.clone();
                let hs_done_clone = hs_done_rx.clone();
                tokio::spawn(async move {
                    let _stream_guard = stream_guard;
                    if let Err(err) = handle_quic_stream(
                        conn_clone,
                        peer_ip,
                        auth_clone,
                        hs_done_clone,
                        send,
                        recv,
                        hub,
                        quic_conn_id,
                    )
                    .await
                    {
                        debug!(peer = %remote, error = %err, "quic bi-stream closed");
                    }
                });
            }
            Err(quinn::ConnectionError::ApplicationClosed(_))
            | Err(quinn::ConnectionError::LocallyClosed) => break,
            Err(err) => {
                warn!(peer = %remote, error = %err, "quic connection accept_bi ended");
                break;
            }
        }
    }
}

async fn read_register_packet(recv: &mut quinn::RecvStream) -> Result<RelayRegisterPacket> {
    let mut hdr = [0u8; RELAY_REGISTER_HEADER_LEN];
    recv.read_exact(&mut hdr)
        .await
        .context("failed to read RP header")?;
    let payload_len = u16::from_be_bytes([hdr[5], hdr[6]]) as usize;
    if payload_len > MAX_RELAY_REGISTER_LEN {
        anyhow::bail!(
            "RP payload_len {payload_len} exceeds MAX_RELAY_REGISTER_LEN ({MAX_RELAY_REGISTER_LEN})"
        );
    }
    let mut full = Vec::with_capacity(RELAY_REGISTER_HEADER_LEN + payload_len);
    full.extend_from_slice(&hdr);
    if payload_len > 0 {
        let mut body = vec![0u8; payload_len];
        recv.read_exact(&mut body)
            .await
            .context("failed to read RP payload")?;
        full.extend_from_slice(&body);
    }
    RelayRegisterPacket::decode(&full).context("invalid RelayRegisterPacket")
}

#[allow(clippy::too_many_arguments)]
async fn handle_quic_stream(
    conn: quinn::Connection,
    peer_ip: IpAddr,
    auth: QuicAuthSignal,
    mut hs_done_rx: watch::Receiver<bool>,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    hub: Arc<RelayHub>,
    quic_conn_id: u64,
) -> Result<()> {
    let pkt = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_register_packet(&mut recv)).await {
        Ok(Ok(pkt)) => pkt,
        Ok(Err(err)) => {
            hub.record_rejected_auth_for_ip(peer_ip);
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: format!("invalid registration packet: {err}"),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, send.write_all(&encoded)).await;
            }
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_millis(250), send.stopped()).await;
            conn.close(0u32.into(), b"auth_rejected");
            return Ok(());
        }
        Err(_) => {
            hub.record_rejected_auth_for_ip(peer_ip);
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "handshake timeout".to_string(),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, send.write_all(&encoded)).await;
            }
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_millis(250), send.stopped()).await;
            conn.close(0u32.into(), b"handshake_timeout");
            return Ok(());
        }
    };

    let channel = pkt.channel;
    // Replay-safe 0-RTT guard: never let an unconfirmed 0-RTT Control registration kick or preempt
    // an already-active paired room session.
    if channel == Channel::Control
        && !*hs_done_rx.borrow()
        && hub.room_has_active_pair(&pkt.payload.room_id)
    {
        let wait_res = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            while !*hs_done_rx.borrow() {
                if hs_done_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        if wait_res.is_err() {
            conn.close(0u32.into(), b"zero_rtt_confirm_timeout");
            return Ok(());
        }
    }
    let reg = hub.register_with_transport(&pkt, Some(quic_conn_id));
    if !reg.accepted {
        hub.record_ip_auth_failure(peer_ip);
        if let Ok(init_bytes) = reg.initial_reply.encode() {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, send.write_all(&init_bytes)).await;
        }
        let _ = send.finish();
        if !auth.is_authenticated() {
            let _ = tokio::time::timeout(Duration::from_millis(250), send.stopped()).await;
            conn.close(0u32.into(), b"auth_rejected");
        }
        return Ok(());
    }

    auth.mark_authenticated();
    let peer_id = reg.peer_id;
    let _peer_guard = PeerRegistrationGuard::new(Arc::clone(&hub), peer_id);

    let init_bytes = reg
        .initial_reply
        .encode()
        .context("failed to encode initial RelayReply")?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, send.write_all(&init_bytes))
        .await
        .context("initial raw RelayReply write timeout")?
        .context("failed to write initial raw RelayReply")?;

    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (close_tx, mut close_rx) = watch::channel(false);

    let mut writer_guard = AbortOnDrop::new(tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            match outbound {
                RelayOutbound::InitialReply(rr) => {
                    if let Ok(encoded) = rr.encode() {
                        if !matches!(
                            tokio::time::timeout(QUIC_WRITE_TIMEOUT, send.write_all(&encoded)).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                }
                RelayOutbound::NoticeReply(rr) => {
                    if channel == Channel::Control {
                        if let Ok(encoded) = rr.encode() {
                            if !matches!(
                                tokio::time::timeout(
                                    QUIC_WRITE_TIMEOUT,
                                    write_length_prefixed_vectored(&mut send, &encoded),
                                )
                                .await,
                                Ok(Ok(()))
                            ) {
                                break;
                            }
                        }
                    }
                }
                RelayOutbound::Data(bytes) => {
                    if !matches!(
                        tokio::time::timeout(
                            QUIC_WRITE_TIMEOUT,
                            write_length_prefixed_vectored(&mut send, &bytes),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                RelayOutbound::Close(maybe_rr) => {
                    if channel == Channel::Control {
                        if let Some(rr) = maybe_rr {
                            if let Ok(encoded) = rr.encode() {
                                let _ = tokio::time::timeout(
                                    HANDSHAKE_TIMEOUT,
                                    write_length_prefixed_vectored(&mut send, &encoded),
                                )
                                .await;
                            }
                        }
                    }
                    let _ = send.finish();
                    break;
                }
            }
        }
        let _ = close_tx.send(true);
    }));

    let (max_record_len, initial_buf_cap) = match channel {
        Channel::Control => (MAX_CONTROL_WIRE_RECORD_LEN, INITIAL_CONTROL_RECORD_BUF_CAP),
        Channel::Media => (MAX_WIRE_RECORD_LEN, INITIAL_MEDIA_RECORD_BUF_CAP),
    };
    let mut chunk = [0u8; RECORD_READ_CHUNK_BYTES];
    loop {
        let mut len_buf = [0u8; 4];
        let read_len_res = tokio::select! {
            biased;
            _ = close_rx.changed() => {
                if *close_rx.borrow() {
                    break;
                }
                continue;
            }
            res = recv.read_exact(&mut len_buf) => res,
        };
        if read_len_res.is_err() {
            break;
        }
        let record_len = u32::from_be_bytes(len_buf) as usize;
        if record_len > max_record_len {
            break;
        }
        let mut buf = Vec::with_capacity(record_len.min(initial_buf_cap));
        let mut body_ok = true;
        while buf.len() < record_len {
            let remaining = record_len - buf.len();
            let to_read = remaining.min(chunk.len());
            let read_chunk_res = tokio::select! {
                biased;
                _ = close_rx.changed() => {
                    if *close_rx.borrow() {
                        body_ok = false;
                        break;
                    }
                    continue;
                }
                res = recv.read(&mut chunk[..to_read]) => res,
            };
            match read_chunk_res {
                Ok(Some(n)) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                _ => {
                    body_ok = false;
                    break;
                }
            }
        }
        if !body_ok {
            break;
        }

        let bytes = Bytes::from(buf);
        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
            hub.record_rejected_auth_for_ip(peer_ip);
            warn!(peer_id, "disconnecting peer attempting to forward forged RelayReply over QUIC");
            break;
        }
        if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
            tokio::select! {
                biased;
                _ = close_rx.changed() => break,
                res = peer_tx.send(RelayOutbound::Data(bytes)) => {
                    match res {
                        Ok(()) => hub.record_bytes_relayed(record_len),
                        Err(_) => break,
                    }
                }
            }
        }
    }

    drop(_peer_guard);
    writer_guard.finish_or_abort(WRITER_DRAIN_TIMEOUT).await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use std::task::Waker;

    use crate::geo::{CnIpTable, GeoPolicyMode, VpsRegion};

    #[derive(Debug)]
    struct DummyPoller;
    impl UdpPoller for DummyPoller {
        fn poll_writable(self: Pin<&mut Self>, _cx: &mut TaskContext) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug)]
    struct MockStunUdpSocket {
        inbound: StdMutex<VecDeque<(SocketAddr, Vec<u8>)>>,
        sent: StdMutex<Vec<(SocketAddr, Vec<u8>)>>,
    }

    impl AsyncUdpSocket for MockStunUdpSocket {
        fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
            Box::pin(DummyPoller)
        }
        fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
            self.sent
                .lock()
                .unwrap()
                .push((transmit.destination, transmit.contents.to_vec()));
            Ok(())
        }
        fn poll_recv(
            &self,
            _cx: &mut TaskContext,
            bufs: &mut [IoSliceMut<'_>],
            meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            let mut q = self.inbound.lock().unwrap();
            let mut n = 0usize;
            while n < bufs.len() {
                let Some((addr, pkt)) = q.pop_front() else {
                    break;
                };
                let len = pkt.len().min(bufs[n].len());
                bufs[n][..len].copy_from_slice(&pkt[..len]);
                meta[n] = RecvMeta {
                    addr,
                    len,
                    stride: len,
                    ..Default::default()
                };
                n += 1;
            }
            if n == 0 {
                Poll::Pending
            } else {
                Poll::Ready(Ok(n))
            }
        }
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok("0.0.0.0:9444".parse().unwrap())
        }
    }

    #[test]
    fn stun_mux_udp_socket_silently_drops_blocked_geo_ips() {
        let geo_guard = Arc::new(
            GeoAccessGuard::new(
                GeoPolicyMode::BlockCn,
                VpsRegion::Overseas,
                CnIpTable::embedded(),
                &[],
            )
            .unwrap(),
        );
        let cn_peer: SocketAddr = "223.5.5.5:40001".parse().unwrap();
        let overseas_peer: SocketAddr = "8.8.8.8:40002".parse().unwrap();

        let mut cn_req = [0u8; STUN_REQ_LEN];
        cn_req[0..4].copy_from_slice(&STUN_REQ_MAGIC);
        cn_req[4..12].copy_from_slice(&[0x11; 8]);

        let mut overseas_req = [0u8; STUN_REQ_LEN];
        overseas_req[0..4].copy_from_slice(&STUN_REQ_MAGIC);
        overseas_req[4..12].copy_from_slice(&[0x22; 8]);

        let mock = Arc::new(MockStunUdpSocket {
            inbound: StdMutex::new(VecDeque::from([
                (cn_peer, cn_req.to_vec()),
                (overseas_peer, overseas_req.to_vec()),
            ])),
            sent: StdMutex::new(Vec::new()),
        });
        let mux = StunMuxUdpSocket {
            inner: Arc::clone(&mock) as Arc<dyn AsyncUdpSocket>,
            geo_guard: Arc::clone(&geo_guard),
        };

        let mut b0 = [0u8; 256];
        let mut b1 = [0u8; 256];
        let mut bufs = [IoSliceMut::new(&mut b0), IoSliceMut::new(&mut b1)];
        let mut metas = [RecvMeta::default(); 2];
        let mut cx = TaskContext::from_waker(Waker::noop());
        let poll = mux.poll_recv(&mut cx, &mut bufs, &mut metas);
        assert!(matches!(poll, Poll::Pending), "both STUN packets are consumed from QUIC recv");

        let sent = mock.sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "blocked CN IP MUST receive zero STUN reflection");
        assert_eq!(sent[0].0, overseas_peer);
        assert_eq!(&sent[0].1[..4], &STUN_RESP_MAGIC);
        assert_eq!(&sent[0].1[4..12], &[0x22; 8]);
        assert_eq!(geo_guard.blocked_count(), 1);
    }
}
