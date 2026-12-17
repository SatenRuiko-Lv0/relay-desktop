use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    encode_quic_record, Channel, RelayRegisterPacket, RelayReply, RelayStatus,
    MAX_CONTROL_WIRE_RECORD_LEN, MAX_RELAY_REGISTER_LEN, MAX_WIRE_RECORD_LEN,
    RELAY_REGISTER_HEADER_LEN, RELAY_REPLY_MAGIC,
};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::hub::{PeerRegistrationGuard, RelayHub, RelayOutbound};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const QUIC_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BI_STREAMS_PER_QUIC_CONN: usize = 32;
const INITIAL_RECORD_BUF_CAP: usize = 8 * 1024;
const RECORD_READ_CHUNK_BYTES: usize = 16 * 1024;

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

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
#[derive(Debug)]
struct StunMuxUdpSocket {
    inner: Arc<dyn AsyncUdpSocket>,
}

impl StunMuxUdpSocket {
    fn handle_stun_request(&self, slice: &[u8], peer: SocketAddr, dst_ip: Option<IpAddr>) {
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
                let is_stun = {
                    let slice = &bufs[i][..pkt_len];
                    if slice.len() == STUN_REQ_LEN && slice[0..4] == STUN_REQ_MAGIC {
                        self.handle_stun_request(slice, meta[i].addr, meta[i].dst_ip);
                        true
                    } else {
                        false
                    }
                };
                if !is_stun {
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
/// (`STUN_REQ_MAGIC` -> `STUN_RESP_MAGIC`) with zero extra VPS ports.
pub fn bind_quic_endpoint_with_stun(
    server_cfg: quinn::ServerConfig,
    listen_addr: SocketAddr,
) -> Result<quinn::Endpoint> {
    let std_sock = std::net::UdpSocket::bind(listen_addr)
        .with_context(|| format!("failed to bind quic_listen {listen_addr}"))?;
    let runtime = quinn::default_runtime()
        .ok_or_else(|| anyhow::anyhow!("no active tokio runtime for QUIC endpoint"))?;
    let wrapped = runtime
        .wrap_udp_socket(std_sock)
        .with_context(|| format!("failed to wrap quic UDP socket {listen_addr}"))?;
    let mux = Arc::new(StunMuxUdpSocket { inner: wrapped });
    quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(server_cfg),
        mux,
        runtime,
    )
    .with_context(|| format!("failed to create QUIC+STUN endpoint on {listen_addr}"))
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
                let Some(conn_permit) = hub.try_acquire_connection(peer_ip) else {
                    debug!(peer = %incoming.remote_address(), "refusing quic connection due to concurrency or rate limit");
                    incoming.refuse();
                    continue;
                };
                let hub = Arc::clone(&hub);
                tokio::spawn(async move {
                    let _permit = conn_permit;
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await {
                        Ok(Ok(conn)) => {
                            let conn_id = hub.register_quic_connection(conn.clone());
                            let _quic_guard = QuicConnGuard {
                                hub: Arc::clone(&hub),
                                quic_conn_id: conn_id,
                            };
                            handle_quic_connection(conn, peer_ip, Arc::clone(&hub), conn_id).await;
                        }
                        Ok(Err(err)) => {
                            debug!(error = %err, "quic incoming handshake failed");
                        }
                        Err(_) => {
                            debug!(%peer_ip, "quic incoming handshake timed out");
                        }
                    }
                });
            }
        }
    }
    Ok(())
}

async fn handle_quic_connection(
    conn: quinn::Connection,
    peer_ip: IpAddr,
    hub: Arc<RelayHub>,
    quic_conn_id: u64,
) {
    let remote = conn.remote_address();
    let authenticated = Arc::new(AtomicBool::new(false));
    let auth_deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let mut accepted_streams = 0usize;
    loop {
        let is_authed = authenticated.load(Ordering::Acquire);
        let accepted = if is_authed {
            conn.accept_bi().await
        } else {
            match tokio::time::timeout_at(auth_deadline, conn.accept_bi()).await {
                Ok(res) => res,
                Err(_) => {
                    hub.record_rejected_auth_for_ip(peer_ip);
                    conn.close(0u32.into(), b"handshake_timeout");
                    break;
                }
            }
        };

        match accepted {
            Ok((send, recv)) => {
                accepted_streams += 1;
                if (!authenticated.load(Ordering::Acquire) && accepted_streams > 2)
                    || accepted_streams > MAX_BI_STREAMS_PER_QUIC_CONN
                {
                    hub.record_rejected_auth_for_ip(peer_ip);
                    conn.close(0u32.into(), b"too_many_streams");
                    break;
                }
                let hub = Arc::clone(&hub);
                let conn_clone = conn.clone();
                let authed_clone = Arc::clone(&authenticated);
                tokio::spawn(async move {
                    if let Err(err) = handle_quic_stream(
                        conn_clone,
                        peer_ip,
                        authed_clone,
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

async fn handle_quic_stream(
    conn: quinn::Connection,
    peer_ip: IpAddr,
    authenticated: Arc<AtomicBool>,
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
    let reg = hub.register_with_transport(&pkt, Some(quic_conn_id));
    if !reg.accepted {
        hub.record_ip_auth_failure(peer_ip);
        if let Ok(init_bytes) = reg.initial_reply.encode() {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, send.write_all(&init_bytes)).await;
        }
        let _ = send.finish();
        if !authenticated.load(Ordering::Acquire) {
            let _ = tokio::time::timeout(Duration::from_millis(250), send.stopped()).await;
            conn.close(0u32.into(), b"auth_rejected");
        }
        return Ok(());
    }

    authenticated.store(true, Ordering::Release);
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

    let _writer_guard = AbortOnDrop(tokio::spawn(async move {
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
                            if let Ok(framed) = encode_quic_record(&encoded) {
                                if !matches!(
                                    tokio::time::timeout(
                                        QUIC_WRITE_TIMEOUT,
                                        send.write_all(&framed),
                                    )
                                    .await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                        }
                    }
                }
                RelayOutbound::Data(bytes) => {
                    if let Ok(framed) = encode_quic_record(&bytes) {
                        if !matches!(
                            tokio::time::timeout(QUIC_WRITE_TIMEOUT, send.write_all(&framed)).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                }
                RelayOutbound::Close(maybe_rr) => {
                    if channel == Channel::Control {
                        if let Some(rr) = maybe_rr {
                            if let Ok(encoded) = rr.encode() {
                                if let Ok(framed) = encode_quic_record(&encoded) {
                                    let _ = tokio::time::timeout(
                                        HANDSHAKE_TIMEOUT,
                                        send.write_all(&framed),
                                    )
                                    .await;
                                }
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

    let max_record_len = match channel {
        Channel::Control => MAX_CONTROL_WIRE_RECORD_LEN,
        Channel::Media => MAX_WIRE_RECORD_LEN,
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
        let mut buf = Vec::with_capacity(record_len.min(INITIAL_RECORD_BUF_CAP));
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

    Ok(())
}
