//! Single-port zero-certificate `Noise-IKpsk2` 0-RTT TCP relay server.
//!
//! Runs on the exact same TCP port as `noise_udp` (`9444/tcp`, IPv4 + companion `[::]` IPv6),
//! reusing the exact same static X25519 keypair, PSK (`rp-key://v1/...`), GeoIP guard, replay
//! cache, session capacity, and directory hub.
//!
//! Framing:
//! - Handshake: `[u16 BE len][PKT_INIT_0RTT (0x10)]` -> `[u16 BE len][PKT_INIT_RESP (0x11)]`
//!   (silently closes with 0 bytes written on any GeoIP/rate-limit/`mac1`/replay/timestamp failure).
//! - Control / Directory post-auth: `[u32 BE len][PKT_DATA (0x12)]` using split `NoiseTxCipher` /
//!   `NoiseRxCipher` carrying `NOISE_INNER_REL_DATA` (`0x01`), `NOISE_INNER_KEEPALIVE` (`0x04`),
//!   or `NOISE_INNER_CLOSE` (`0x05`).
//! - Media (`"RP"` `Channel::Media`): dedicated TCP socket authenticated in `0x10`, entering
//!   Linux zero-copy `splice(2)` `relay_bidirectional_media` when both peers use `NoiseTcp` /
//!   `RawTcp`, or framed `[u32 BE len][Mode B record]` when paired cross-transport with `NoiseUdp`.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    accept_0rtt, Channel, NoiseDataCipher, NoiseRxCipher, NoiseServerAccepted, NoiseTxCipher,
    RelayRegisterPacket, RelayReply, RelayStatus, MAX_CONTROL_WIRE_RECORD_LEN, MAX_WIRE_RECORD_LEN,
    NOISE_DIR_EARLY_PREFIX, NOISE_INNER_CLOSE, NOISE_INNER_KEEPALIVE, NOISE_INNER_REL_DATA,
    RELAY_REPLY_MAGIC,
};
use serde_json::json;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::hub::{
    preview_tier_to_str, DirectoryBroadcastEvent, PeerRegistrationGuard, RawTcpMediaBind,
    RelayHub, RelayOutbound, MAX_PREVIEW_BYTES,
};
use crate::noise_udp::{
    begin_persistent_dir_stream, execute_oneshot_dir_action, process_persistent_dir_request,
    token_matches_noise_psk, unix_now_ms, DirectoryRequest, NoiseSharedState, PersistentDirMode,
    MAX_DIR_PREAUTH_BYTES, NOISE_SESSION_IDLE_TIMEOUT, PREVIEW_WATCH_INTERVAL_MS,
};
use crate::tcp_relay::{
    configure_raw_tcp_socket, relay_bidirectional_media, write_length_prefixed_vectored,
    AbortOnDrop, RawTcpMediaGuard, WRITER_DRAIN_TIMEOUT,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const MEDIA_PAIR_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const MEDIA_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const INIT_MIN_LEN: usize = 81;
const INIT_MAX_LEN: usize = 1280;
const MAX_DIR_MSG_LEN: usize = 512 * 1024 + 64;
const INITIAL_CONTROL_BUF_CAP: usize = 8 * 1024;
const INITIAL_MEDIA_BUF_CAP: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 16 * 1024;
const NOISE_DATA_OVERHEAD: usize = 64;

struct TcpSessionSlotGuard {
    shared: Arc<NoiseSharedState>,
}

impl Drop for TcpSessionSlotGuard {
    fn drop(&mut self) {
        self.shared.release_session();
    }
}

pub fn bind_noise_tcp_listener(listen_addr: SocketAddr) -> Result<TcpListener> {
    let domain = if listen_addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .with_context(|| format!("failed to create noise_tcp socket for {listen_addr}"))?;
    let _ = sock.set_reuse_address(true);
    sock.set_nonblocking(true)?;
    sock.bind(&listen_addr.into())
        .with_context(|| format!("failed to bind noise_tcp listen {listen_addr}"))?;
    sock.listen(1024)
        .with_context(|| format!("failed to listen noise_tcp {listen_addr}"))?;
    let std_listener: std::net::TcpListener = sock.into();
    Ok(TcpListener::from_std(std_listener)?)
}

pub fn bind_companion_ipv6_noise_tcp_listener(port: u16) -> Option<TcpListener> {
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let sock = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).ok()?;
    sock.set_only_v6(true).ok()?;
    let _ = sock.set_reuse_address(true);
    sock.set_nonblocking(true).ok()?;
    sock.bind(&v6_addr.into()).ok()?;
    sock.listen(1024).ok()?;
    let std_listener: std::net::TcpListener = sock.into();
    TcpListener::from_std(std_listener).ok()
}

async fn write_u16_framed(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    let len = u16::try_from(payload.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "init frame too large"))?;
    let mut buf = Vec::with_capacity(2 + payload.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
    stream.write_all(&buf).await
}

async fn read_u16_framed(
    stream: &mut TcpStream,
    min_len: usize,
    max_len: usize,
) -> std::io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len < min_len || len > max_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid init frame length",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn read_u32_framed_cancellable<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_len: usize,
    initial_cap: usize,
    close_rx: &mut watch::Receiver<bool>,
    kick_epoch_rx: &mut watch::Receiver<u64>,
    initial_kick_epoch: u64,
    idle_timeout: Duration,
) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + idle_timeout;
    let mut len_buf = [0u8; 4];
    let len_res = tokio::select! {
        biased;
        _ = close_rx.changed() => {
            if *close_rx.borrow() {
                return None;
            }
            return None;
        }
        res = kick_epoch_rx.changed() => {
            if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                return None;
            }
            return None;
        }
        res = tokio::time::timeout_at(deadline, reader.read_exact(&mut len_buf)) => res,
    };
    let Ok(Ok(_)) = len_res else {
        return None;
    };
    let record_len = u32::from_be_bytes(len_buf) as usize;
    if record_len == 0 || record_len > max_len {
        return None;
    }
    let mut buf = Vec::with_capacity(record_len.min(initial_cap));
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    while buf.len() < record_len {
        let remaining = record_len - buf.len();
        let to_read = remaining.min(chunk.len());
        let read_res = tokio::select! {
            biased;
            _ = close_rx.changed() => return None,
            res = kick_epoch_rx.changed() => {
                if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                    return None;
                }
                return None;
            }
            res = tokio::time::timeout_at(deadline, reader.read(&mut chunk[..to_read])) => res,
        };
        match read_res {
            Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
    Some(buf)
}

async fn write_encrypted_packet<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    tx: &mut NoiseTxCipher,
    scratch: &mut Vec<u8>,
    inner_type: u8,
    payload: &[u8],
    timeout: Duration,
) -> bool {
    if tx.encrypt_packet_into(inner_type, payload, scratch).is_err() {
        return false;
    }
    matches!(
        tokio::time::timeout(timeout, write_length_prefixed_vectored(writer, scratch)).await,
        Ok(Ok(()))
    )
}

/// Runs the single-port zero-certificate `Noise-IKpsk2` 0-RTT TCP server listener loop.
pub async fn run_noise_tcp_listener_with_shared(
    listener: TcpListener,
    server_priv: [u8; 32],
    server_pub: [u8; 32],
    hub: Arc<RelayHub>,
    shared: Arc<NoiseSharedState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut token_ver_rx = hub.subscribe_token_version();
    let mut active_psk = core_proto::derive_psk_bytes(&hub.current_token());

    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            ep = token_ver_rx.changed() => {
                if ep.is_ok() {
                    active_psk = core_proto::derive_psk_bytes(&hub.current_token());
                }
            }
            accept_res = listener.accept() => {
                let (stream, peer) = match accept_res {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "noise_tcp accept error");
                        continue;
                    }
                };
                let peer_ip = peer.ip();
                let now_inst = Instant::now();

                // 1. GeoIP + pre-auth rate-limit silent close BEFORE reading a single byte.
                if !hub.geo_guard().is_allowed(peer_ip) {
                    debug!(%peer, "silently dropping TCP connection blocked by GeoIP policy");
                    continue;
                }
                if shared.is_init_rate_limited(peer_ip, now_inst) {
                    continue;
                }
                if !shared.try_reserve_session() {
                    continue;
                }
                let slot_guard = TcpSessionSlotGuard {
                    shared: Arc::clone(&shared),
                };
                let hub_c = Arc::clone(&hub);
                let shared_c = Arc::clone(&shared);
                let psk = active_psk;
                tokio::spawn(async move {
                    let _slot = slot_guard;
                    handle_noise_tcp_conn(stream, peer_ip, server_priv, server_pub, psk, hub_c, shared_c)
                        .await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_noise_tcp_conn(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    server_priv: [u8; 32],
    server_pub: [u8; 32],
    active_psk: [u8; 32],
    hub: Arc<RelayHub>,
    shared: Arc<NoiseSharedState>,
) {
    configure_raw_tcp_socket(&stream);

    // 2. Read `[u16 BE init_len][PKT_INIT_0RTT]` and verify constant-time `mac1`, timestamp, replay.
    let Ok(Ok(init_pkt)) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_u16_framed(&mut stream, INIT_MIN_LEN, INIT_MAX_LEN),
    )
    .await
    else {
        shared.record_init_failure(peer_ip, Instant::now());
        return;
    };

    let now_inst = Instant::now();
    let accepted_opt = {
        let mut replay_cache = shared.replay_cache.lock().unwrap();
        accept_0rtt(
            &server_priv,
            &server_pub,
            &active_psk,
            &mut replay_cache,
            &init_pkt,
            unix_now_ms(),
            now_inst,
        )
    };
    let Some(accepted) = accepted_opt else {
        shared.record_init_failure(peer_ip, now_inst);
        return;
    };

    // Subscribe BEFORE auth/registration so concurrent kick_all() can never be missed.
    let mut kick_epoch_rx = hub.subscribe_kick_epoch();
    let initial_kick_epoch = *kick_epoch_rx.borrow();

    let Some(conn_permit) = hub.try_acquire_connection(peer_ip) else {
        return;
    };

    let early = accepted.early_payload.clone();
    if !early.is_empty() {
        dispatch_early_payload(
            stream,
            peer_ip,
            accepted,
            early,
            hub,
            conn_permit,
            kick_epoch_rx,
            initial_kick_epoch,
        )
        .await;
        return;
    }

    // Empty `early_payload` probe: reply `PKT_INIT_RESP(&[])` then read first encrypted frame.
    let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &[]) else {
        return;
    };
    if !matches!(
        tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut stream, &resp_pkt)).await,
        Ok(Ok(()))
    ) {
        return;
    }
    let cipher = NoiseDataCipher::new(accepted.into_session_keys());
    let (tx, mut rx) = cipher.into_split();
    let mut scratch = Vec::with_capacity(256);
    let (_dummy_close_tx, mut close_rx) = watch::channel(false);
    let Some(raw_first) = read_u32_framed_cancellable(
        &mut stream,
        MAX_DIR_PREAUTH_BYTES + NOISE_DATA_OVERHEAD,
        INITIAL_CONTROL_BUF_CAP,
        &mut close_rx,
        &mut kick_epoch_rx,
        initial_kick_epoch,
        HANDSHAKE_TIMEOUT,
    )
    .await
    else {
        return;
    };
    let Ok((NOISE_INNER_REL_DATA, first_payload)) = rx.decrypt_packet(&raw_first, Instant::now())
    else {
        return;
    };
    dispatch_deferred_payload(
        stream,
        peer_ip,
        tx,
        rx,
        &mut scratch,
        first_payload,
        hub,
        conn_permit,
        kick_epoch_rx,
        initial_kick_epoch,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_early_payload(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    accepted: NoiseServerAccepted,
    early: Vec<u8>,
    hub: Arc<RelayHub>,
    conn_permit: crate::hub::ConnectionPermit,
    mut kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
) {
    // 1. Directory RPC (`DIR:...`).
    if let Some(json_bytes) = early.strip_prefix(NOISE_DIR_EARLY_PREFIX) {
        if json_bytes.len() > MAX_DIR_PREAUTH_BYTES {
            let err = json!({ "ok": false, "error": "directory payload too large" }).to_string();
            if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), err.as_bytes()) {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut stream, &pkt))
                    .await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        let Ok(text) = std::str::from_utf8(json_bytes) else {
            return;
        };
        let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) else {
            return;
        };
        if !token_matches_noise_psk(&hub, &req.relay_token) {
            hub.record_rejected_auth_for_ip(peer_ip);
            let err = json!({ "ok": false, "error": "invalid relay_token" }).to_string();
            if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), err.as_bytes()) {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut stream, &pkt))
                    .await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        if matches!(
            req.action.as_str(),
            "list_hosts" | "get_geo_policy" | "set_geo_policy"
        ) {
            let resp_json = execute_oneshot_dir_action(req, &hub).await.to_string();
            if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), resp_json.as_bytes()) {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut stream, &pkt))
                    .await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        let (init_resp_json, mode_opt) = begin_persistent_dir_stream(req, &hub);
        let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), init_resp_json.as_bytes()) else {
            return;
        };
        if !matches!(
            tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut stream, &resp_pkt)).await,
            Ok(Ok(()))
        ) {
            return;
        }
        if let Some(mode) = mode_opt {
            let (tx, rx) = NoiseDataCipher::new(accepted.into_session_keys()).into_split();
            run_persistent_noise_tcp_dir_loop(
                stream,
                tx,
                rx,
                hub,
                mode,
                kick_epoch_rx,
                initial_kick_epoch,
            )
            .await;
        } else {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
        }
        return;
    }

    // 2. Relay registration (`"RP"` Control or Media).
    if early.len() >= 7 && &early[..2] == b"RP" {
        let Ok(pkt) = RelayRegisterPacket::decode(&early) else {
            return;
        };
        if !token_matches_noise_psk(&hub, &pkt.payload.relay_token) {
            hub.record_rejected_auth_for_ip(peer_ip);
            let rej = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "invalid relay_token".into(),
            };
            if let Ok(enc) = rej.encode() {
                if let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &enc) {
                    let _ = tokio::time::timeout(
                        HANDSHAKE_TIMEOUT,
                        write_u16_framed(&mut stream, &resp_pkt),
                    )
                    .await;
                }
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }

        if pkt.channel == Channel::Control {
            let reg = hub.register_raw_tcp(
                pkt.role,
                Channel::Control,
                &pkt.payload.room_id,
                pkt.payload.conn_id,
            );
            let Ok(init_bytes) = reg.initial_reply.encode() else {
                return;
            };
            let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &init_bytes) else {
                return;
            };
            if !matches!(
                tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut stream, &resp_pkt))
                    .await,
                Ok(Ok(()))
            ) || !reg.accepted
            {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
                return;
            }
            let (tx, rx) = NoiseDataCipher::new(accepted.into_session_keys()).into_split();
            let _held_permit = conn_permit;
            run_noise_tcp_control_loop(
                stream,
                peer_ip,
                tx,
                rx,
                hub,
                reg,
                kick_epoch_rx,
                initial_kick_epoch,
            )
            .await;
            return;
        }

        // Channel::Media: attempt zero-copy `splice(2)` pairing first.
        let bound_reply = RelayReply {
            status: RelayStatus::MediaBound,
            reason: "media bound".to_string(),
        };
        let Ok(bound_enc) = bound_reply.encode() else {
            return;
        };
        let Ok(bound_resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &bound_enc) else {
            return;
        };
        let Ok(bound_len_u16) = u16::try_from(bound_resp_pkt.len()) else {
            return;
        };
        let mut bound_reply_wire = Vec::with_capacity(2 + bound_resp_pkt.len());
        bound_reply_wire.extend_from_slice(&bound_len_u16.to_be_bytes());
        bound_reply_wire.extend_from_slice(&bound_resp_pkt);

        let (stream_opt, permit_opt, bind) = hub.try_bind_raw_tcp_media(
            &pkt.payload.room_id,
            pkt.role,
            pkt.payload.conn_id,
            stream,
            bound_reply_wire,
            Some(conn_permit),
        );
        match bind {
            RawTcpMediaBind::HandedOff => {
                // Waiting peer now owns both sockets & permits, writes our `MediaBound`, and splices.
            }
            RawTcpMediaBind::Waiting {
                eff_conn_id,
                peer_rx,
                mut cancel_rx,
            } => {
                let _media_guard = RawTcpMediaGuard {
                    hub: Arc::clone(&hub),
                    room_id: pkt.payload.room_id.clone(),
                    eff_conn_id,
                    role: pkt.role,
                };
                let mut my_stream = stream_opt.expect("waiting bind retains stream");
                let _my_permit = permit_opt;
                let waiting_reply = RelayReply {
                    status: RelayStatus::RegisteredWaiting,
                    reason: "media registered waiting".to_string(),
                };
                let Ok(waiting_enc) = waiting_reply.encode() else {
                    return;
                };
                let Ok(waiting_pkt) = accepted.encode_init_resp(unix_now_ms(), &waiting_enc) else {
                    return;
                };
                if !matches!(
                    tokio::time::timeout(
                        HANDSHAKE_TIMEOUT,
                        write_u16_framed(&mut my_stream, &waiting_pkt),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                    return;
                }
                let peer_handoff_opt = tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => None,
                    res = kick_epoch_rx.changed() => {
                        let _ = res;
                        None
                    }
                    res = tokio::time::timeout(MEDIA_PAIR_WAIT_TIMEOUT, peer_rx) => match res {
                        Ok(Ok(ph)) => Some(ph),
                        _ => None,
                    }
                };
                let Some(mut peer_handoff) = peer_handoff_opt else {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                    return;
                };
                let _peer_permit = peer_handoff.permit.take();
                if !matches!(
                    tokio::time::timeout(
                        HANDSHAKE_TIMEOUT,
                        peer_handoff
                            .stream
                            .write_all(&peer_handoff.bound_reply_wire),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                    return;
                }
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {}
                    _ = kick_epoch_rx.changed() => {}
                    relayed = relay_bidirectional_media(&mut my_stream, &mut peer_handoff.stream) => {
                        if relayed > 0 {
                            hub.record_bytes_relayed(relayed as usize);
                        }
                    }
                }
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, my_stream.shutdown()).await;
                let _ =
                    tokio::time::timeout(HANDSHAKE_TIMEOUT, peer_handoff.stream.shutdown()).await;
            }
            RawTcpMediaBind::Rejected(reply) => {
                let mut s = stream_opt.expect("rejected bind retains stream");
                if let Ok(enc) = reply.encode() {
                    if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), &enc) {
                        let _ =
                            tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut s, &pkt))
                                .await;
                    }
                }
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.shutdown()).await;
            }
            RawTcpMediaBind::FallbackFramed => {
                let mut s = stream_opt.expect("fallback bind retains stream");
                let _held_permit = permit_opt;
                let reg = hub.register_raw_tcp(
                    pkt.role,
                    Channel::Media,
                    &pkt.payload.room_id,
                    pkt.payload.conn_id,
                );
                if let Ok(enc) = reg.initial_reply.encode() {
                    if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), &enc) {
                        if !matches!(
                            tokio::time::timeout(HANDSHAKE_TIMEOUT, write_u16_framed(&mut s, &pkt))
                                .await,
                            Ok(Ok(()))
                        ) {
                            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.shutdown()).await;
                            return;
                        }
                    }
                }
                if !reg.accepted {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.shutdown()).await;
                    return;
                }
                run_framed_media_loop(s, peer_ip, hub, reg, kick_epoch_rx, initial_kick_epoch)
                    .await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_deferred_payload(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    mut tx: NoiseTxCipher,
    rx: NoiseRxCipher,
    scratch: &mut Vec<u8>,
    payload: Vec<u8>,
    hub: Arc<RelayHub>,
    conn_permit: crate::hub::ConnectionPermit,
    kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
) {
    if let Some(json_bytes) = payload.strip_prefix(NOISE_DIR_EARLY_PREFIX) {
        if json_bytes.len() > MAX_DIR_PREAUTH_BYTES {
            let err = json!({ "ok": false, "error": "directory payload too large" }).to_string();
            let _ = write_encrypted_packet(
                &mut stream,
                &mut tx,
                scratch,
                NOISE_INNER_REL_DATA,
                err.as_bytes(),
                HANDSHAKE_TIMEOUT,
            )
            .await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        let Ok(text) = std::str::from_utf8(json_bytes) else {
            return;
        };
        let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) else {
            return;
        };
        if !token_matches_noise_psk(&hub, &req.relay_token) {
            hub.record_rejected_auth_for_ip(peer_ip);
            let err = json!({ "ok": false, "error": "invalid relay_token" }).to_string();
            let _ = write_encrypted_packet(
                &mut stream,
                &mut tx,
                scratch,
                NOISE_INNER_REL_DATA,
                err.as_bytes(),
                HANDSHAKE_TIMEOUT,
            )
            .await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        if matches!(
            req.action.as_str(),
            "list_hosts" | "get_geo_policy" | "set_geo_policy"
        ) {
            let resp = execute_oneshot_dir_action(req, &hub).await.to_string();
            let _ = write_encrypted_packet(
                &mut stream,
                &mut tx,
                scratch,
                NOISE_INNER_REL_DATA,
                resp.as_bytes(),
                HANDSHAKE_TIMEOUT,
            )
            .await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        let (init_resp, mode_opt) = begin_persistent_dir_stream(req, &hub);
        if !write_encrypted_packet(
            &mut stream,
            &mut tx,
            scratch,
            NOISE_INNER_REL_DATA,
            init_resp.as_bytes(),
            HANDSHAKE_TIMEOUT,
        )
        .await
        {
            return;
        }
        if let Some(mode) = mode_opt {
            run_persistent_noise_tcp_dir_loop(
                stream,
                tx,
                rx,
                hub,
                mode,
                kick_epoch_rx,
                initial_kick_epoch,
            )
            .await;
        }
        return;
    }

    if payload.len() >= 7 && &payload[..2] == b"RP" {
        let Ok(pkt) = RelayRegisterPacket::decode(&payload) else {
            return;
        };
        if pkt.channel != Channel::Control {
            return;
        }
        if !token_matches_noise_psk(&hub, &pkt.payload.relay_token) {
            hub.record_rejected_auth_for_ip(peer_ip);
            let rej = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "invalid relay_token".into(),
            };
            if let Ok(enc) = rej.encode() {
                let _ = write_encrypted_packet(
                    &mut stream,
                    &mut tx,
                    scratch,
                    NOISE_INNER_REL_DATA,
                    &enc,
                    HANDSHAKE_TIMEOUT,
                )
                .await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        let reg = hub.register_raw_tcp(
            pkt.role,
            Channel::Control,
            &pkt.payload.room_id,
            pkt.payload.conn_id,
        );
        if let Ok(enc) = reg.initial_reply.encode() {
            if !write_encrypted_packet(
                &mut stream,
                &mut tx,
                scratch,
                NOISE_INNER_REL_DATA,
                &enc,
                HANDSHAKE_TIMEOUT,
            )
            .await
            {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
                return;
            }
        }
        if !reg.accepted {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.shutdown()).await;
            return;
        }
        let _held_permit = conn_permit;
        run_noise_tcp_control_loop(
            stream,
            peer_ip,
            tx,
            rx,
            hub,
            reg,
            kick_epoch_rx,
            initial_kick_epoch,
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_noise_tcp_control_loop(
    stream: TcpStream,
    peer_ip: IpAddr,
    mut tx: NoiseTxCipher,
    mut rx_cipher: NoiseRxCipher,
    hub: Arc<RelayHub>,
    reg: crate::hub::RegisteredPeer,
    mut kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
) {
    let _peer_guard = PeerRegistrationGuard::new(Arc::clone(&hub), reg.peer_id);
    let mut outbound_rx = reg.rx;
    let target_slot = reg.target_slot;
    let (mut read_half, mut write_half) = stream.into_split();
    let (close_tx, mut close_rx) = watch::channel(false);
    let (stop_writer_tx, mut stop_writer_rx) = watch::channel::<Option<bool>>(None);

    // Dedicated full-duplex writer task prevents mutual Control backpressure deadlocks.
    let mut writer_guard = AbortOnDrop::new(tokio::spawn(async move {
        let mut write_scratch = Vec::with_capacity(INITIAL_CONTROL_BUF_CAP);
        loop {
            tokio::select! {
                biased;
                res = stop_writer_rx.changed() => {
                    let send_close_frame = res.is_ok() && *stop_writer_rx.borrow() == Some(true);
                    if send_close_frame {
                        let _ = write_encrypted_packet(
                            &mut write_half,
                            &mut tx,
                            &mut write_scratch,
                            NOISE_INNER_CLOSE,
                            &[],
                            HANDSHAKE_TIMEOUT,
                        )
                        .await;
                    }
                    break;
                }
                out_opt = outbound_rx.recv() => {
                    match out_opt {
                        Some(RelayOutbound::InitialReply(rr)) | Some(RelayOutbound::NoticeReply(rr)) => {
                            if let Ok(enc) = rr.encode() {
                                if !write_encrypted_packet(
                                    &mut write_half,
                                    &mut tx,
                                    &mut write_scratch,
                                    NOISE_INNER_REL_DATA,
                                    &enc,
                                    MEDIA_WRITE_TIMEOUT,
                                ).await {
                                    break;
                                }
                            }
                        }
                        Some(RelayOutbound::Data(bytes)) => {
                            if !write_encrypted_packet(
                                &mut write_half,
                                &mut tx,
                                &mut write_scratch,
                                NOISE_INNER_REL_DATA,
                                &bytes,
                                MEDIA_WRITE_TIMEOUT,
                            ).await {
                                break;
                            }
                        }
                        Some(RelayOutbound::Close(maybe_rr)) => {
                            if let Some(rr) = maybe_rr {
                                if let Ok(enc) = rr.encode() {
                                    let _ = write_encrypted_packet(
                                        &mut write_half,
                                        &mut tx,
                                        &mut write_scratch,
                                        NOISE_INNER_REL_DATA,
                                        &enc,
                                        HANDSHAKE_TIMEOUT,
                                    ).await;
                                }
                            }
                            let _ = write_encrypted_packet(
                                &mut write_half,
                                &mut tx,
                                &mut write_scratch,
                                NOISE_INNER_CLOSE,
                                &[],
                                HANDSHAKE_TIMEOUT,
                            ).await;
                            break;
                        }
                        None => {
                            let _ = write_encrypted_packet(
                                &mut write_half,
                                &mut tx,
                                &mut write_scratch,
                                NOISE_INNER_CLOSE,
                                &[],
                                HANDSHAKE_TIMEOUT,
                            ).await;
                            break;
                        }
                    }
                }
            }
        }
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_half.shutdown()).await;
        let _ = close_tx.send(true);
    }));

    let mut len_buf = [0u8; 4];
    let mut body_buf: Vec<u8> = Vec::new();
    let mut len_pos = 0usize;
    let mut target_len: Option<usize> = None;
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    let mut last_rx = Instant::now();
    let mut send_close = false;

    'ctrl: loop {
        let idle_deadline = tokio::time::Instant::from_std(last_rx) + NOISE_SESSION_IDLE_TIMEOUT;
        tokio::select! {
            biased;
            _ = close_rx.changed() => {
                break 'ctrl;
            }
            res = kick_epoch_rx.changed() => {
                if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                    send_close = true;
                    break 'ctrl;
                }
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                send_close = true;
                break 'ctrl;
            }
            read_res = async {
                if let Some(expected_len) = target_len {
                    let rem = expected_len - body_buf.len();
                    let to_read = rem.min(READ_CHUNK_BYTES);
                    read_half.read(&mut chunk[..to_read]).await
                } else {
                    read_half.read(&mut len_buf[len_pos..]).await
                }
            } => {
                let Ok(n) = read_res else { break 'ctrl; };
                if n == 0 {
                    break 'ctrl;
                }
                if target_len.is_none() {
                    len_pos += n;
                    if len_pos < 4 {
                        continue;
                    }
                    let rlen = u32::from_be_bytes(len_buf) as usize;
                    len_pos = 0;
                    if rlen == 0 || rlen > MAX_CONTROL_WIRE_RECORD_LEN + NOISE_DATA_OVERHEAD {
                        break 'ctrl;
                    }
                    target_len = Some(rlen);
                    body_buf = Vec::with_capacity(rlen.min(INITIAL_CONTROL_BUF_CAP));
                    continue;
                }
                body_buf.extend_from_slice(&chunk[..n]);
                if body_buf.len() < target_len.unwrap() {
                    continue;
                }
                let raw = std::mem::take(&mut body_buf);
                target_len = None;
                let now = Instant::now();
                let Ok((inner_type, plaintext)) = rx_cipher.decrypt_packet(&raw, now) else {
                    break 'ctrl;
                };
                last_rx = now;
                match inner_type {
                    NOISE_INNER_REL_DATA => {
                        let bytes = Bytes::from(plaintext);
                        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
                            hub.record_rejected_auth_for_ip(peer_ip);
                            warn!(
                                peer_id = reg.peer_id,
                                "disconnecting peer attempting to forward forged RelayReply over Noise-TCP"
                            );
                            send_close = true;
                            break 'ctrl;
                        }
                        if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
                            let len = bytes.len();
                            tokio::select! {
                                biased;
                                _ = close_rx.changed() => break 'ctrl,
                                res = peer_tx.send(RelayOutbound::Data(bytes)) => {
                                    match res {
                                        Ok(()) => hub.record_bytes_relayed(len),
                                        Err(_) => break 'ctrl,
                                    }
                                }
                            }
                        }
                    }
                    NOISE_INNER_KEEPALIVE => {}
                    NOISE_INNER_CLOSE => break 'ctrl,
                    _ => {}
                }
            }
        }
    }

    drop(_peer_guard);
    let _ = stop_writer_tx.send(Some(send_close));
    writer_guard.finish_or_abort(WRITER_DRAIN_TIMEOUT).await;
}

async fn run_framed_media_loop(
    stream: TcpStream,
    peer_ip: IpAddr,
    hub: Arc<RelayHub>,
    reg: crate::hub::RegisteredPeer,
    mut kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
) {
    let _peer_guard = PeerRegistrationGuard::new(Arc::clone(&hub), reg.peer_id);
    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (mut read_half, mut write_half) = stream.into_split();
    let (close_tx, mut close_rx) = watch::channel(false);

    let mut writer_guard = AbortOnDrop::new(tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            match outbound {
                RelayOutbound::Data(bytes) => {
                    if !matches!(
                        tokio::time::timeout(
                            MEDIA_WRITE_TIMEOUT,
                            write_length_prefixed_vectored(&mut write_half, &bytes),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                RelayOutbound::Close(_) => {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_half.shutdown()).await;
                    break;
                }
                RelayOutbound::InitialReply(_) | RelayOutbound::NoticeReply(_) => {}
            }
        }
        let _ = close_tx.send(true);
    }));

    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        let mut len_buf = [0u8; 4];
        let read_len_res = tokio::select! {
            biased;
            _ = close_rx.changed() => break,
            res = kick_epoch_rx.changed() => {
                if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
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
        if record_len > MAX_WIRE_RECORD_LEN {
            break;
        }
        let mut buf = Vec::with_capacity(record_len.min(INITIAL_MEDIA_BUF_CAP));
        let mut body_ok = true;
        while buf.len() < record_len {
            let remaining = record_len - buf.len();
            let to_read = remaining.min(chunk.len());
            let read_chunk_res = tokio::select! {
                biased;
                _ = close_rx.changed() => {
                    body_ok = false;
                    break;
                }
                res = kick_epoch_rx.changed() => {
                    if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                        body_ok = false;
                        break;
                    }
                    continue;
                }
                res = read_half.read(&mut chunk[..to_read]) => res,
            };
            match read_chunk_res {
                Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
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
            warn!(
                peer_id = reg.peer_id,
                "disconnecting peer attempting to forward forged RelayReply over Noise-TCP media"
            );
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
}

async fn run_persistent_noise_tcp_dir_loop(
    stream: TcpStream,
    mut tx: NoiseTxCipher,
    mut rx_cipher: NoiseRxCipher,
    hub: Arc<RelayHub>,
    mut mode: PersistentDirMode,
    mut kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
) {
    let tx_ref = &mut tx;
    let (mut read_half, mut write_half) = stream.into_split();
    let mut write_scratch = Vec::with_capacity(INITIAL_CONTROL_BUF_CAP);
    let mut dir_events_rx = hub.subscribe_directory_events();
    let mut watch_state_rx = hub.subscribe_preview_watch_state();
    let mut last_rx = Instant::now();
    let mut send_close = false;

    if matches!(mode, PersistentDirMode::Watch { .. }) {
        for snap in hub.list_host_previews() {
            let msg = json!({ "ok": true, "event": "preview", "preview": snap.as_ref() }).to_string();
            if !write_encrypted_packet(
                &mut write_half,
                tx_ref,
                &mut write_scratch,
                NOISE_INNER_REL_DATA,
                msg.as_bytes(),
                MEDIA_WRITE_TIMEOUT,
            )
            .await
            {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_half.shutdown()).await;
                return;
            }
        }
    }

    let mut len_buf = [0u8; 4];
    let mut body_buf: Vec<u8> = Vec::new();
    let mut len_pos = 0usize;
    let mut target_len: Option<usize> = None;
    let mut chunk = [0u8; READ_CHUNK_BYTES];

    'dir: loop {
        let idle_deadline = tokio::time::Instant::from_std(last_rx) + NOISE_SESSION_IDLE_TIMEOUT;
        tokio::select! {
            biased;
            res = kick_epoch_rx.changed() => {
                if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                    send_close = true;
                    break 'dir;
                }
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                send_close = true;
                break 'dir;
            }
            ev = dir_events_rx.recv(), if matches!(mode, PersistentDirMode::Watch { .. }) => {
                match ev {
                    Ok(DirectoryBroadcastEvent::HostsUpdated) => {
                        let msg = json!({ "ok": true, "event": "hosts", "hosts": hub.list_online_hosts() }).to_string();
                        if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_REL_DATA, msg.as_bytes(), MEDIA_WRITE_TIMEOUT).await {
                            break 'dir;
                        }
                    }
                    Ok(DirectoryBroadcastEvent::PreviewUpdated(snap)) => {
                        let msg = json!({ "ok": true, "event": "preview", "preview": snap.as_ref() }).to_string();
                        if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_REL_DATA, msg.as_bytes(), MEDIA_WRITE_TIMEOUT).await {
                            break 'dir;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let msg = json!({ "ok": true, "event": "hosts", "hosts": hub.list_online_hosts() }).to_string();
                        if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_REL_DATA, msg.as_bytes(), MEDIA_WRITE_TIMEOUT).await {
                            break 'dir;
                        }
                        for snap in hub.list_host_previews() {
                            let pmsg = json!({ "ok": true, "event": "preview", "preview": snap.as_ref() }).to_string();
                            if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_REL_DATA, pmsg.as_bytes(), MEDIA_WRITE_TIMEOUT).await {
                                break 'dir;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break 'dir,
                }
            }
            ws_ch = watch_state_rx.changed(), if matches!(mode, PersistentDirMode::Announce { .. }) => {
                if ws_ch.is_err() { break 'dir; }
                let (active, tier) = *watch_state_rx.borrow();
                let max_bytes = if tier >= 2 { MAX_PREVIEW_BYTES } else { 64 * 1024 };
                let msg = json!({
                    "ok": true,
                    "event": "preview_watch",
                    "active": active,
                    "max_preview_bytes": max_bytes,
                    "preview_quality": preview_tier_to_str(tier),
                    "interval_ms": PREVIEW_WATCH_INTERVAL_MS,
                }).to_string();
                if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_REL_DATA, msg.as_bytes(), MEDIA_WRITE_TIMEOUT).await {
                    break 'dir;
                }
            }
            read_res = async {
                if let Some(expected_len) = target_len {
                    let rem = expected_len - body_buf.len();
                    let to_read = rem.min(READ_CHUNK_BYTES);
                    read_half.read(&mut chunk[..to_read]).await
                } else {
                    read_half.read(&mut len_buf[len_pos..]).await
                }
            } => {
                let Ok(n) = read_res else { break 'dir; };
                if n == 0 { break 'dir; }
                if target_len.is_none() {
                    len_pos += n;
                    if len_pos < 4 { continue; }
                    let rlen = u32::from_be_bytes(len_buf) as usize;
                    len_pos = 0;
                    if rlen == 0 || rlen > MAX_DIR_MSG_LEN { break 'dir; }
                    target_len = Some(rlen);
                    body_buf = Vec::with_capacity(rlen.min(INITIAL_CONTROL_BUF_CAP));
                    continue;
                }
                body_buf.extend_from_slice(&chunk[..n]);
                if body_buf.len() < target_len.unwrap() { continue; }
                let raw = std::mem::take(&mut body_buf);
                target_len = None;
                let now = Instant::now();
                let Ok((inner_type, plaintext)) = rx_cipher.decrypt_packet(&raw, now) else {
                    break 'dir;
                };
                last_rx = now;
                match inner_type {
                    NOISE_INNER_REL_DATA => {
                        let json_bytes = plaintext.strip_prefix(NOISE_DIR_EARLY_PREFIX).unwrap_or(&plaintext);
                        let Ok(text) = std::str::from_utf8(json_bytes) else { continue; };
                        let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) else { continue; };
                        if !token_matches_noise_psk(&hub, &req.relay_token) {
                            send_close = true;
                            break 'dir;
                        }
                        if let Some(resp) = process_persistent_dir_request(&hub, &mut mode, req) {
                            if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_REL_DATA, resp.as_bytes(), MEDIA_WRITE_TIMEOUT).await {
                                break 'dir;
                            }
                        }
                    }
                    NOISE_INNER_KEEPALIVE => {
                        if !write_encrypted_packet(&mut write_half, tx_ref, &mut write_scratch, NOISE_INNER_KEEPALIVE, &[], MEDIA_WRITE_TIMEOUT).await {
                            break 'dir;
                        }
                    }
                    NOISE_INNER_CLOSE => break 'dir,
                    _ => {}
                }
            }
        }
    }

    if send_close {
        let _ = write_encrypted_packet(
            &mut write_half,
            tx_ref,
            &mut write_scratch,
            NOISE_INNER_CLOSE,
            &[],
            HANDSHAKE_TIMEOUT,
        )
        .await;
    }
    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, write_half.shutdown()).await;
}
