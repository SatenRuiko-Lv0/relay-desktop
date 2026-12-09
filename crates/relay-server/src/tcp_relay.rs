use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    encode_quic_record, Channel, RawTcpChallenge, RawTcpRegisterPacket, RelayReply, RelayStatus,
    MAX_ROOM_ID_LEN, MAX_WIRE_RECORD_LEN, RAW_TCP_KEEPALIVE_CAP_TAG, RAW_TCP_MAGIC,
    RAW_TCP_REGISTER_HEADER_LEN, RELAY_REPLY_MAGIC,
};
use rand::rngs::OsRng;
use rand::RngCore;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::warn;

use crate::hub::{RawTcpMediaBind, RelayHub, RelayOutbound};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const MEDIA_PAIR_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-write stall timeout for paired raw TCP Media forwarding (`30s`, matching `hbbr`).
/// Read idle is governed by TCP keepalive (`20s` + `5s`) and `cancel_rx` tied to `Channel::Control`
/// so a completely static desktop never drops mid-session.
const MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MEDIA_COPY_BUF_BYTES: usize = 64 * 1024;

pub fn configure_raw_tcp_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    // Leave OS TCP SO_SNDBUF / SO_RCVBUF autotuning enabled to avoid kernel-side bufferbloat.
    let sock = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(5));
    let _ = sock.set_tcp_keepalive(&keepalive);
}

async fn copy_half_with_write_timeout<R, W>(reader: &mut R, writer: &mut W) -> std::io::Result<u64>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; MEDIA_COPY_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            let _ = writer.shutdown().await;
            return Ok(total);
        }
        tokio::time::timeout(MEDIA_WRITE_TIMEOUT, writer.write_all(&buf[..n]))
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "raw tcp media relay write timed out",
                )
            })??;
        total = total.saturating_add(n as u64);
    }
}

async fn relay_bidirectional_media(a: &mut TcpStream, b: &mut TcpStream) -> u64 {
    let (mut ar, mut aw) = a.split();
    let (mut br, mut bw) = b.split();
    let mut a_to_b = std::pin::pin!(copy_half_with_write_timeout(&mut ar, &mut bw));
    let mut b_to_a = std::pin::pin!(copy_half_with_write_timeout(&mut br, &mut aw));
    tokio::select! {
        res = &mut a_to_b => res.unwrap_or(0),
        res = &mut b_to_a => res.unwrap_or(0),
    }
}

async fn read_raw_register_packet(stream: &mut TcpStream) -> Result<RawTcpRegisterPacket> {
    let mut hdr = [0u8; RAW_TCP_REGISTER_HEADER_LEN];
    stream
        .read_exact(&mut hdr)
        .await
        .context("failed to read RPR1 header")?;
    let room_len = u16::from_be_bytes([hdr[47], hdr[48]]) as usize;
    if room_len == 0 || room_len > MAX_ROOM_ID_LEN {
        anyhow::bail!("invalid RPR1 room_id length {room_len}");
    }
    let mut full = Vec::with_capacity(RAW_TCP_REGISTER_HEADER_LEN + room_len);
    full.extend_from_slice(&hdr);
    let mut room_buf = vec![0u8; room_len];
    stream
        .read_exact(&mut room_buf)
        .await
        .context("failed to read RPR1 room_id")?;
    full.extend_from_slice(&room_buf);
    RawTcpRegisterPacket::decode(&full).context("invalid RawTcpRegisterPacket")
}

/// Handles a Raw TCP Relay (`"RPT1"`) connection multiplexed on the same TCP port as WSS (`:8443`).
///
/// - Zero outer TLS (all payload records are already E2EE ChaCha20-Poly1305 with X25519 + Ed25519).
/// - Zero WebSocket framing / XOR masking overhead.
/// - Challenge-response HMAC-SHA256 authentication (`RPN1` -> `RPR1`) so `relay_token` never
///   traverses the wire in cleartext, plus 0-RTT NAT-reflected public TCP address delivery.
/// - Zero-copy `tokio::io::copy_bidirectional` byte-pipe for Raw TCP Media pairs (`hbbr`-style).
pub async fn handle_raw_tcp_connection(mut stream: TcpStream, hub: Arc<RelayHub>) -> Result<()> {
    configure_raw_tcp_socket(&stream);

    let mut magic = [0u8; 4];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut magic))
        .await
        .context("raw tcp magic read timeout")?
        .context("raw tcp magic read failed")?;
    if magic != RAW_TCP_MAGIC {
        anyhow::bail!("unexpected raw tcp magic");
    }

    let mut nonce = [0u8; 16];
    OsRng.fill_bytes(&mut nonce);
    let challenge = RawTcpChallenge {
        nonce,
        reflected_addr: stream.peer_addr().ok(),
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(&challenge.encode()))
        .await
        .context("raw tcp challenge write timeout")?
        .context("raw tcp challenge write failed")?;

    let pkt = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_raw_register_packet(&mut stream))
        .await
    {
        Ok(Ok(pkt)) => pkt,
        Ok(Err(err)) => {
            hub.record_rejected_auth();
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: format!("invalid raw tcp registration packet: {err}"),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = stream.write_all(&encoded).await;
            }
            let _ = stream.shutdown().await;
            return Ok(());
        }
        Err(_) => {
            hub.record_rejected_auth();
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "raw tcp handshake timeout".to_string(),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = stream.write_all(&encoded).await;
            }
            let _ = stream.shutdown().await;
            return Ok(());
        }
    };

    if !pkt.verify_mac(&hub.current_token(), &nonce) {
        hub.record_rejected_auth();
        let reply = RelayReply {
            status: RelayStatus::AuthRejected,
            reason: "invalid raw tcp relay_token HMAC".to_string(),
        };
        if let Ok(encoded) = reply.encode() {
            let _ = stream.write_all(&encoded).await;
        }
        let _ = stream.shutdown().await;
        return Ok(());
    }

    if pkt.channel == Channel::Media {
        let (stream_opt, bind) =
            hub.try_bind_raw_tcp_media(&pkt.room_id, pkt.role, pkt.conn_id, stream);
        match bind {
            RawTcpMediaBind::HandedOff => {
                // Waiting peer's task now owns both sockets, writes our initial `MediaBound` reply,
                // and runs zero-copy `copy_bidirectional`.
                return Ok(());
            }
            RawTcpMediaBind::Waiting {
                eff_conn_id,
                peer_rx,
                mut cancel_rx,
            } => {
                let mut my_stream = stream_opt.expect("waiting bind retains stream");
                let waiting_reply = RelayReply {
                    status: RelayStatus::RegisteredWaiting,
                    reason: "media registered waiting".to_string(),
                };
                if let Ok(encoded) = waiting_reply.encode() {
                    if my_stream.write_all(&encoded).await.is_err() {
                        hub.cleanup_raw_tcp_media(&pkt.room_id, eff_conn_id, pkt.role);
                        return Ok(());
                    }
                }

                let peer_stream_opt = tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => None,
                    res = tokio::time::timeout(MEDIA_PAIR_WAIT_TIMEOUT, peer_rx) => {
                        match res {
                            Ok(Ok(ps)) => Some(ps),
                            _ => None,
                        }
                    }
                };

                let Some(mut peer_stream) = peer_stream_opt else {
                    hub.cleanup_raw_tcp_media(&pkt.room_id, eff_conn_id, pkt.role);
                    let _ = my_stream.shutdown().await;
                    return Ok(());
                };

                // Deliver the single initial `MediaBound` reply to the second-arriving peer
                // before entering zero-copy byte-pipe mode.
                let bound_reply = RelayReply {
                    status: RelayStatus::MediaBound,
                    reason: "media bound".to_string(),
                };
                if let Ok(encoded) = bound_reply.encode() {
                    if peer_stream.write_all(&encoded).await.is_err() {
                        hub.cleanup_raw_tcp_media(&pkt.room_id, eff_conn_id, pkt.role);
                        let _ = my_stream.shutdown().await;
                        return Ok(());
                    }
                }

                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {}
                    relayed = relay_bidirectional_media(&mut my_stream, &mut peer_stream) => {
                        if relayed > 0 {
                            hub.record_bytes_relayed(relayed as usize);
                        }
                    }
                }

                hub.cleanup_raw_tcp_media(&pkt.room_id, eff_conn_id, pkt.role);
                let _ = my_stream.shutdown().await;
                let _ = peer_stream.shutdown().await;
                return Ok(());
            }
            RawTcpMediaBind::Rejected(reply) => {
                let mut s = stream_opt.expect("rejected bind retains stream");
                if let Ok(encoded) = reply.encode() {
                    let _ = s.write_all(&encoded).await;
                }
                let _ = s.shutdown().await;
                return Ok(());
            }
            RawTcpMediaBind::FallbackFramed => {
                stream = stream_opt.expect("fallback bind retains stream");
            }
        }
    }

    handle_framed_raw_tcp(stream, hub, pkt).await
}

async fn handle_framed_raw_tcp(
    mut stream: TcpStream,
    hub: Arc<RelayHub>,
    pkt: RawTcpRegisterPacket,
) -> Result<()> {
    let channel = pkt.channel;
    let reg = hub.register_raw_tcp(pkt.role, channel, &pkt.room_id, pkt.conn_id);
    let mut initial_reply = reg.initial_reply;
    if reg.accepted && channel == Channel::Control && !initial_reply.supports_raw_tcp_keepalive() {
        if !initial_reply.reason.is_empty() {
            initial_reply.reason.push(';');
        }
        initial_reply.reason.push_str(RAW_TCP_KEEPALIVE_CAP_TAG);
    }
    let init_bytes = initial_reply
        .encode()
        .context("failed to encode initial raw tcp RelayReply")?;
    stream
        .write_all(&init_bytes)
        .await
        .context("failed to write initial raw tcp RelayReply")?;

    if !reg.accepted {
        let _ = stream.shutdown().await;
        return Ok(());
    }

    let peer_id = reg.peer_id;
    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (mut read_half, mut write_half) = stream.into_split();
    let (close_tx, mut close_rx) = watch::channel(false);

    let writer_task = tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            match outbound {
                RelayOutbound::InitialReply(rr) => {
                    if let Ok(encoded) = rr.encode() {
                        if write_half.write_all(&encoded).await.is_err() {
                            break;
                        }
                    }
                }
                RelayOutbound::NoticeReply(rr) => {
                    if channel == Channel::Control {
                        if let Ok(encoded) = rr.encode() {
                            if let Ok(framed) = encode_quic_record(&encoded) {
                                if write_half.write_all(&framed).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                RelayOutbound::Data(bytes) => {
                    if let Ok(framed) = encode_quic_record(&bytes) {
                        if write_half.write_all(&framed).await.is_err() {
                            break;
                        }
                    }
                }
                RelayOutbound::Close(maybe_rr) => {
                    if channel == Channel::Control {
                        if let Some(rr) = maybe_rr {
                            if let Ok(encoded) = rr.encode() {
                                if let Ok(framed) = encode_quic_record(&encoded) {
                                    let _ = write_half.write_all(&framed).await;
                                }
                            }
                        }
                    }
                    let _ = write_half.shutdown().await;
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
            res = read_half.read_exact(&mut len_buf) => res,
        };
        if read_len_res.is_err() {
            break;
        }
        let record_len = u32::from_be_bytes(len_buf) as usize;
        if record_len == 0 && channel == Channel::Control {
            // Swallow 0-length Raw TCP Control keepalive probes before forwarding to peer / hub.
            continue;
        }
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
            res = read_half.read_exact(&mut buf) => res,
        };
        if read_body_res.is_err() {
            break;
        }

        let bytes = Bytes::from(buf);
        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
            hub.record_rejected_auth();
            warn!(
                peer_id,
                "disconnecting peer attempting to forward forged RelayReply over Raw TCP"
            );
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
