use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    encode_quic_record, Channel, RelayRegisterPacket, RelayReply, RelayStatus,
    MAX_RELAY_REGISTER_LEN, MAX_WIRE_RECORD_LEN, RELAY_REGISTER_HEADER_LEN, RELAY_REPLY_MAGIC,
};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::hub::{RelayHub, RelayOutbound};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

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
                let hub = Arc::clone(&hub);
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let conn_id = hub.register_quic_connection(conn.clone());
                            handle_quic_connection(conn, Arc::clone(&hub), conn_id).await;
                            hub.unregister_quic_connection(conn_id);
                        }
                        Err(err) => {
                            debug!(error = %err, "quic incoming handshake failed");
                        }
                    }
                });
            }
        }
    }
    Ok(())
}

async fn handle_quic_connection(conn: quinn::Connection, hub: Arc<RelayHub>, quic_conn_id: u64) {
    let remote = conn.remote_address();
    loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                let hub = Arc::clone(&hub);
                tokio::spawn(async move {
                    if let Err(err) = handle_quic_stream(send, recv, hub, quic_conn_id).await {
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
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    hub: Arc<RelayHub>,
    quic_conn_id: u64,
) -> Result<()> {
    let pkt = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_register_packet(&mut recv)).await {
        Ok(Ok(pkt)) => pkt,
        Ok(Err(err)) => {
            hub.record_rejected_auth();
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: format!("invalid registration packet: {err}"),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = send.write_all(&encoded).await;
            }
            let _ = send.finish();
            return Ok(());
        }
        Err(_) => {
            hub.record_rejected_auth();
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "handshake timeout".to_string(),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = send.write_all(&encoded).await;
            }
            let _ = send.finish();
            return Ok(());
        }
    };

    let channel = pkt.channel;
    let reg = hub.register_with_transport(&pkt, Some(quic_conn_id));
    let init_bytes = reg
        .initial_reply
        .encode()
        .context("failed to encode initial RelayReply")?;
    send.write_all(&init_bytes)
        .await
        .context("failed to write initial raw RelayReply")?;

    if !reg.accepted {
        let _ = send.finish();
        return Ok(());
    }

    let peer_id = reg.peer_id;
    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (close_tx, mut close_rx) = watch::channel(false);

    let writer_task = tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            match outbound {
                RelayOutbound::InitialReply(rr) => {
                    if let Ok(encoded) = rr.encode() {
                        if send.write_all(&encoded).await.is_err() {
                            break;
                        }
                    }
                }
                RelayOutbound::NoticeReply(rr) => {
                    if channel == Channel::Control {
                        if let Ok(encoded) = rr.encode() {
                            if let Ok(framed) = encode_quic_record(&encoded) {
                                if send.write_all(&framed).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                RelayOutbound::Data(bytes) => {
                    if let Ok(framed) = encode_quic_record(&bytes) {
                        if send.write_all(&framed).await.is_err() {
                            break;
                        }
                    }
                }
                RelayOutbound::Close(maybe_rr) => {
                    if channel == Channel::Control {
                        if let Some(rr) = maybe_rr {
                            if let Ok(encoded) = rr.encode() {
                                if let Ok(framed) = encode_quic_record(&encoded) {
                                    let _ = send.write_all(&framed).await;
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
    });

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
        if record_len > MAX_WIRE_RECORD_LEN {
            break;
        }
        let mut buf = vec![0u8; record_len];
        let read_body_res = tokio::select! {
            biased;
            _ = close_rx.changed() => {
                if *close_rx.borrow() {
                    break;
                }
                continue;
            }
            res = recv.read_exact(&mut buf) => res,
        };
        if read_body_res.is_err() {
            break;
        }

        let bytes = Bytes::from(buf);
        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
            hub.record_rejected_auth();
            warn!(peer_id, "disconnecting peer attempting to forward forged RelayReply over QUIC");
            break;
        }
        if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
            tokio::select! {
                biased;
                _ = close_rx.changed() => break,
                res = peer_tx.send(RelayOutbound::Data(bytes)) => {
                    if res.is_ok() {
                        hub.record_bytes_relayed(record_len);
                    }
                }
            }
        }
    }

    hub.unregister(peer_id);
    writer_task.abort();
    Ok(())
}
