//! Single-port zero-certificate `Noise-IKpsk2` true 0-RTT UDP client transport & directory channel.
//!
//! Features:
//! - DNS resolution with RFC 8305 Happy Eyeballs interleaving (IPv6 first, IPv4 concurrent at 120ms).
//! - Process-local live-address cache (5 min TTL) enabling true 0-RTT on single-IP and warm dual-stack hosts.
//! - Zero-copy unreliable media datagrams (`<= 1150B` outer packets) with adaptive GF(256) RS-FEC
//!   (0% parity overhead on clean links such as `VLESS Reality` TCP tunnels).
//! - Selective-ACK reliable streams for `Control` (`stream 0`), directory RPC (`stream 0`),
//!   and reliable media headers / >96 KiB keyframes (`stream 1`).

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use core_proto::{
    derive_psk_bytes, initiate_0rtt, random_session_id, AdaptiveFecSelector, Channel,
    NoiseClientPending, NoiseDataCipher, NoiseSessionKeys, RelAckFrame, RelDataFrame,
    RelayEndpointConfig, RelayRegisterPacket, RelayRegisterPayload, RelayReply, RelayStatus,
    ReliableStreamEndpoint, RELAY_REPLY_MAGIC, NOISE_DIR_EARLY_PREFIX, NOISE_INIT_MAX_EARLY_PAYLOAD,
    NOISE_INNER_CLOSE, NOISE_INNER_KEEPALIVE, NOISE_INNER_MEDIA_DGRAM, NOISE_INNER_REL_ACK,
    NOISE_INNER_REL_DATA, NOISE_MEDIA_MAX_DGRAM_BYTES, NOISE_STREAM_CONTROL_OR_DIR,
    NOISE_STREAM_RELIABLE_MEDIA, NOISE_UDP_MAX_PACKET_BYTES,
};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinSet;

use crate::error::TransportError;
use crate::tls::interleave_happy_eyeballs_addrs;
use crate::traits::{
    wait_watch_true, SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
    TransportKind, TransportMessage,
};
use crate::udp_fec::{
    encode_fec_datagrams_with_parity_pct, FecReassembler, UDP_FEC_MAX_MSG_BYTES,
};

const NOISE_ADDR_CACHE_TTL: Duration = Duration::from_secs(300);
const NOISE_ADDR_STAGGER: Duration = Duration::from_millis(120);
const NOISE_WARM_FALLBACK_DELAY: Duration = Duration::from_millis(400);
const NOISE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const NOISE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const NOISE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const NOISE_ACTOR_TICK: Duration = Duration::from_millis(15);
const NOISE_MAX_DATAGRAM_RX: usize = 2048;
const NOISE_TX_BURST_PKTS: usize = 6;
const NOISE_TX_PACE_INTERVAL: Duration = Duration::from_millis(1);
const MAX_PACED_TX_PKTS: usize = 1024;
const NOISE_TELEMETRY_INTERVAL: Duration = Duration::from_secs(1);
const NOISE_RELIABLE_BARRIER_MAX_HOLD: Duration = Duration::from_millis(400);

#[inline]
fn wrapping_seq_ge(a: u32, b: u32) -> bool {
    a == b || a.wrapping_sub(b) < (u32::MAX / 2)
}

fn push_paced_pkt(queue: &mut VecDeque<(bool, Vec<u8>)>, is_reliable: bool, pkt: Vec<u8>) {
    if queue.len() >= MAX_PACED_TX_PKTS {
        if is_reliable {
            if let Some(pos) = queue.iter().position(|(rel, _)| !*rel) {
                queue.remove(pos);
            }
        } else if let Some(pos) = queue.iter().position(|(rel, _)| !*rel) {
            queue.remove(pos);
        } else {
            return;
        }
    }
    queue.push_back((is_reliable, pkt));
}

async fn flush_paced_tx(
    socket: &UdpSocket,
    remote: SocketAddr,
    queue: &mut VecDeque<(bool, Vec<u8>)>,
    next_pace_at: &mut Option<tokio::time::Instant>,
    last_tx: &mut Instant,
) {
    let mut sent = 0usize;
    while sent < NOISE_TX_BURST_PKTS {
        let Some((_, pkt)) = queue.pop_front() else {
            break;
        };
        let _ = socket.send_to(&pkt, remote).await;
        *last_tx = Instant::now();
        sent += 1;
    }
    if queue.is_empty() {
        *next_pace_at = None;
    } else {
        *next_pace_at = Some(tokio::time::Instant::now() + NOISE_TX_PACE_INTERVAL);
    }
}

async fn flush_paced_tx_if_due(
    socket: &UdpSocket,
    remote: SocketAddr,
    queue: &mut VecDeque<(bool, Vec<u8>)>,
    next_pace_at: &mut Option<tokio::time::Instant>,
    last_tx: &mut Instant,
) {
    if queue.is_empty() {
        *next_pace_at = None;
        return;
    }
    let due = match *next_pace_at {
        None => true,
        Some(dl) => tokio::time::Instant::now() >= dl,
    };
    if due {
        flush_paced_tx(socket, remote, queue, next_pace_at, last_tx).await;
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn live_addr_cache() -> &'static StdMutex<HashMap<String, (SocketAddr, Instant)>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, (SocketAddr, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn get_cached_live_addr(key: &str) -> Option<SocketAddr> {
    let now = Instant::now();
    let mut map = live_addr_cache().lock().unwrap();
    match map.get(key).copied() {
        Some((addr, ts)) if now.saturating_duration_since(ts) < NOISE_ADDR_CACHE_TTL => Some(addr),
        Some(_) => {
            map.remove(key);
            None
        }
        None => None,
    }
}

fn set_cached_live_addr(key: &str, addr: SocketAddr) {
    let mut map = live_addr_cache().lock().unwrap();
    if map.len() >= 128 && !map.contains_key(key) {
        let now = Instant::now();
        map.retain(|_, (_, ts)| now.saturating_duration_since(*ts) < NOISE_ADDR_CACHE_TTL);
        if map.len() >= 128 {
            map.clear();
        }
    }
    map.insert(key.to_owned(), (addr, Instant::now()));
}

fn clear_cached_live_addr(key: &str) {
    live_addr_cache().lock().unwrap().remove(key);
}

async fn resolve_noise_addrs(addr_str: &str) -> Result<Vec<SocketAddr>, TransportError> {
    let trimmed = addr_str.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Ok(vec![sa]);
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host(trimmed)
        .await
        .map_err(|e| {
            TransportError::InvalidConfig(format!("cannot resolve Noise UDP addr '{addr_str}': {e}"))
        })?
        .collect();
    if resolved.is_empty() {
        return Err(TransportError::InvalidConfig(format!(
            "Noise UDP addr '{addr_str}' resolved to no addresses"
        )));
    }
    Ok(interleave_happy_eyeballs_addrs(resolved))
}

async fn bind_udp_for_remote(remote: SocketAddr) -> Result<UdpSocket, TransportError> {
    let bind_addr = if remote.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    let std_sock = std::net::UdpSocket::bind(bind_addr)?;
    let _ = std_sock.set_nonblocking(true);
    crate::lan::configure_high_throughput_udp_socket(&std_sock);
    Ok(UdpSocket::from_std(std_sock)?)
}

fn extract_noise_key_and_addr(
    endpoint: &RelayEndpointConfig,
) -> Result<(String, [u8; 32], [u8; 32]), TransportError> {
    endpoint.validate()?;
    let pub_key = endpoint.noise_pub.ok_or_else(|| {
        TransportError::InvalidConfig("NoiseUdp requires endpoint.noise_pub".into())
    })?;
    let addr = endpoint.udp_addr().ok_or_else(|| {
        TransportError::InvalidConfig("NoiseUdp requires endpoint udp address".into())
    })?;
    let psk = derive_psk_bytes(&endpoint.relay_token);
    Ok((addr, pub_key, psk))
}

struct HandshakeOutcome {
    socket: UdpSocket,
    remote: SocketAddr,
    keys: NoiseSessionKeys,
    early_resp: Vec<u8>,
}

async fn handshake_single_addr(
    remote: SocketAddr,
    server_pub: [u8; 32],
    psk: [u8; 32],
    early_payload: Vec<u8>,
    timeout: Duration,
) -> Result<HandshakeOutcome, TransportError> {
    let socket = bind_udp_for_remote(remote).await?;
    let retries = [
        Duration::from_millis(250),
        Duration::from_millis(600),
        Duration::from_millis(1200),
    ];
    let mut attempts: Vec<NoiseClientPending> = Vec::with_capacity(retries.len() + 1);
    let (pending, init_pkt) = initiate_0rtt(
        &server_pub,
        &psk,
        random_session_id(),
        unix_now_ms(),
        &early_payload,
    )?;
    socket.send_to(&init_pkt, remote).await?;
    attempts.push(pending);

    let deadline = tokio::time::Instant::now() + timeout;
    let mut retry_idx = 0usize;
    let started = tokio::time::Instant::now();
    let mut rx_buf = vec![0u8; NOISE_MAX_DATAGRAM_RX];

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(TransportError::Timeout {
                stage: "noise_udp_handshake",
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        let next_wake = if retry_idx < retries.len() {
            (started + retries[retry_idx]).min(deadline)
        } else {
            deadline
        };
        let wait = next_wake.saturating_duration_since(now);
        match tokio::time::timeout(wait, socket.recv_from(&mut rx_buf)).await {
            Ok(Ok((n, src))) => {
                if src.port() != remote.port() && src != remote {
                    continue;
                }
                for pending in &attempts {
                    if let Ok((keys, _srv_ts, early_resp)) =
                        pending.complete_handshake(&rx_buf[..n])
                    {
                        return Ok(HandshakeOutcome {
                            socket,
                            remote: src,
                            keys,
                            early_resp,
                        });
                    }
                }
            }
            Ok(Err(e)) => {
                if crate::lan::is_ignorable_udp_probe_error(&e) {
                    return Err(TransportError::Io(e));
                }
                return Err(TransportError::Io(e));
            }
            Err(_) => {
                if retry_idx < retries.len() {
                    retry_idx += 1;
                    // Fresh ephemeral key & timestamp on each retry so server replay cache never drops retries.
                    let (retry_pending, retry_pkt) = initiate_0rtt(
                        &server_pub,
                        &psk,
                        random_session_id(),
                        unix_now_ms(),
                        &early_payload,
                    )?;
                    let _ = socket.send_to(&retry_pkt, remote).await;
                    if attempts.len() < 4 {
                        attempts.push(retry_pending);
                    }
                }
            }
        }
    }
}

async fn race_happy_eyeballs_noise(
    addrs: &[SocketAddr],
    server_pub: [u8; 32],
    psk: [u8; 32],
    early_payload: &[u8],
    timeout: Duration,
) -> Result<HandshakeOutcome, TransportError> {
    if addrs.len() == 1 {
        return handshake_single_addr(addrs[0], server_pub, psk, early_payload.to_vec(), timeout)
            .await;
    }

    let mut join_set: JoinSet<Result<HandshakeOutcome, TransportError>> = JoinSet::new();
    let mut last_err: Option<TransportError> = None;

    for (idx, &remote) in addrs.iter().enumerate() {
        let payload_copy = early_payload.to_vec();
        join_set.spawn(async move {
            handshake_single_addr(remote, server_pub, psk, payload_copy, timeout).await
        });
        if idx + 1 < addrs.len() {
            let stagger = tokio::time::sleep(NOISE_ADDR_STAGGER);
            tokio::pin!(stagger);
            tokio::select! {
                biased;
                joined = join_set.join_next() => {
                    match joined {
                        Some(Ok(Ok(win))) => {
                            join_set.abort_all();
                            return Ok(win);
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
            Ok(Ok(win)) => {
                join_set.abort_all();
                return Ok(win);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(e) => last_err = Some(TransportError::Io(std::io::Error::other(e.to_string()))),
        }
    }

    Err(last_err.unwrap_or(TransportError::Timeout {
        stage: "noise_udp_happy_eyeballs",
        timeout_ms: timeout.as_millis() as u64,
    }))
}

/// Connects via Noise-IKpsk2:
/// - Single address or cached live address: sends `early_payload` directly in `0x10` (**true 0-RTT**).
/// - Cold multi-address (e.g., dual-stack `A + AAAA`):
///   - When `allow_early_on_race == true` (read-only directory ops), races `0x10` carrying `early_payload`.
///   - When `allow_early_on_race == false` (Control registration), probes empty `0x10` first so only
///     the winning stack registers `"RP"`.
async fn connect_noise_endpoint(
    endpoint: &RelayEndpointConfig,
    early_payload: &[u8],
    allow_early_on_race: bool,
    timeout: Duration,
) -> Result<(HandshakeOutcome, bool), TransportError> {
    let (addr_str, server_pub, psk) = extract_noise_key_and_addr(endpoint)?;
    let addrs = resolve_noise_addrs(&addr_str).await?;

    if addrs.len() == 1 {
        let out = handshake_single_addr(
            addrs[0],
            server_pub,
            psk,
            early_payload.to_vec(),
            timeout,
        )
        .await?;
        set_cached_live_addr(&addr_str, out.remote);
        return Ok((out, true));
    }

    if let Some(cached) = get_cached_live_addr(&addr_str) {
        if addrs.contains(&cached) {
            let warm_timeout = NOISE_WARM_FALLBACK_DELAY.min(timeout);
            match handshake_single_addr(
                cached,
                server_pub,
                psk,
                early_payload.to_vec(),
                warm_timeout,
            )
            .await
            {
                Ok(out) => {
                    set_cached_live_addr(&addr_str, out.remote);
                    return Ok((out, true));
                }
                Err(_) => {
                    clear_cached_live_addr(&addr_str);
                }
            }
        }
    }

    let race_payload = if allow_early_on_race {
        early_payload
    } else {
        &[]
    };
    let out = race_happy_eyeballs_noise(&addrs, server_pub, psk, race_payload, timeout).await?;
    set_cached_live_addr(&addr_str, out.remote);
    Ok((out, allow_early_on_race))
}

enum NoiseCmd {
    SendReliable {
        stream_id: u8,
        data: Vec<u8>,
        done: Option<oneshot::Sender<Result<(), TransportError>>>,
    },
    SendMediaDgram {
        payload: Bytes,
        high_redundancy: bool,
        done: Option<oneshot::Sender<Result<(), TransportError>>>,
    },
    ResetMediaStream,
    RecordPeerPacketLoss,
    Keepalive,
    Close,
}

#[derive(Clone)]
struct NoiseSessionShared {
    cmd_tx: mpsc::Sender<NoiseCmd>,
    closed_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
}

fn spawn_noise_session_actor(
    outcome: HandshakeOutcome,
    fec_mode: core_proto::FecMode,
    ctrl_in_tx: mpsc::Sender<Vec<u8>>,
    media_in_tx: Option<mpsc::Sender<Vec<u8>>>,
) -> (NoiseSessionShared, tokio::task::JoinHandle<()>) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<NoiseCmd>(512);
    let (closed_tx, closed_rx) = watch::channel(false);
    let closed_tx_task = closed_tx.clone();

    let handle = tokio::spawn(async move {
        let HandshakeOutcome {
            socket,
            remote,
            keys,
            ..
        } = outcome;
        let mut cipher = NoiseDataCipher::new(keys);
        let mut ctrl_stream = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
        let mut media_stream = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        let mut fec_rx = FecReassembler::new();
        let mut fec_selector = AdaptiveFecSelector::new(fec_mode);
        let mut msg_seq: u32 = 1;
        let mut last_rx = Instant::now();
        let mut last_tx = Instant::now();
        let mut last_telemetry_tx = Instant::now();
        let mut reported_e2e_loss_pm: u16 = 0;
        let mut reliable_barrier: Option<(u32, Instant)> = None;
        let mut paced_tx: VecDeque<(bool, Vec<u8>)> = VecDeque::new();
        let mut next_pace_at: Option<tokio::time::Instant> = None;
        let has_media_channel = media_in_tx.is_some();
        let mut rx_buf = vec![0u8; NOISE_MAX_DATAGRAM_RX];
        let mut tick = tokio::time::interval(NOISE_ACTOR_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let clear_barrier_if_done = |barrier: &mut Option<(u32, Instant)>,
                                     stream: &ReliableStreamEndpoint,
                                     now: Instant| {
            if let Some((seq, deadline)) = *barrier {
                let acked = stream.cum_acked_seq();
                if now >= deadline || (acked != 0 && wrapping_seq_ge(acked, seq)) {
                    *barrier = None;
                }
            }
        };

        let send_encrypted = |sock: &UdpSocket,
                              c: &mut NoiseDataCipher,
                              inner_type: u8,
                              body: &[u8]|
         -> Result<Vec<u8>, TransportError> {
            let pkt = c.encrypt_packet(inner_type, body)?;
            let _ = sock;
            Ok(pkt)
        };

        let mut closing = false;
        loop {
            tokio::select! {
                biased;
                _ = async {
                    if let Some(dl) = next_pace_at {
                        tokio::time::sleep_until(dl).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if next_pace_at.is_some() => {
                    flush_paced_tx(&socket, remote, &mut paced_tx, &mut next_pace_at, &mut last_tx).await;
                }
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        Some(NoiseCmd::SendReliable { stream_id, data, done }) => {
                            let now = Instant::now();
                            let res = if stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                ctrl_stream.queue_message(&data)
                            } else {
                                let r = media_stream.queue_message(&data);
                                if r.is_ok() {
                                    reliable_barrier = Some((
                                        media_stream.last_queued_seq(),
                                        now + NOISE_RELIABLE_BARRIER_MAX_HOLD,
                                    ));
                                }
                                r
                            };
                            if let Some(tx) = done {
                                let _ = tx.send(res.map_err(TransportError::from));
                            }
                            if stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                for raw in ctrl_stream.drain_send_packets(now, 64) {
                                    if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                                        let _ = socket.send_to(&pkt, remote).await;
                                        last_tx = now;
                                    }
                                }
                            } else {
                                for raw in media_stream.drain_send_packets(now, 64) {
                                    if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                                        push_paced_pkt(&mut paced_tx, true, pkt);
                                    }
                                }
                                flush_paced_tx_if_due(&socket, remote, &mut paced_tx, &mut next_pace_at, &mut last_tx).await;
                            }
                        }
                        Some(NoiseCmd::SendMediaDgram { payload, high_redundancy, done }) => {
                            let now = Instant::now();
                            clear_barrier_if_done(&mut reliable_barrier, &media_stream, now);
                            let peer_loss = media_stream
                                .peer_rx_loss_permille()
                                .max(ctrl_stream.peer_rx_loss_permille())
                                .max(reported_e2e_loss_pm);
                            let parity_pct = fec_selector.select_parity_pct(peer_loss, high_redundancy, now);
                            if reliable_barrier.is_none() && payload.len() <= UDP_FEC_MAX_MSG_BYTES {
                                let id = msg_seq;
                                msg_seq = msg_seq.wrapping_add(1);
                                if msg_seq == 0 {
                                    msg_seq = 1;
                                }
                                if let Some(shards) = encode_fec_datagrams_with_parity_pct(
                                    id,
                                    &payload,
                                    NOISE_MEDIA_MAX_DGRAM_BYTES,
                                    parity_pct,
                                ) {
                                    for shard in shards {
                                        // 13B header + 1B inner_type + 16B AEAD tag = 30B overhead.
                                        if shard.len() + 30 <= NOISE_UDP_MAX_PACKET_BYTES {
                                            if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_MEDIA_DGRAM, &shard) {
                                                push_paced_pkt(&mut paced_tx, false, pkt);
                                            }
                                        }
                                    }
                                    flush_paced_tx_if_due(&socket, remote, &mut paced_tx, &mut next_pace_at, &mut last_tx).await;
                                    if let Some(tx) = done {
                                        let _ = tx.send(Ok(()));
                                    }
                                    continue;
                                }
                            }
                            // Oversized IDR (> 96 KiB) or behind an active reliable barrier: send ordered over stream 1.
                            let starts_new_barrier = payload.len() > UDP_FEC_MAX_MSG_BYTES;
                            let res = media_stream.queue_message(&payload).map_err(TransportError::from);
                            if res.is_ok() && starts_new_barrier {
                                reliable_barrier = Some((
                                    media_stream.last_queued_seq(),
                                    now + NOISE_RELIABLE_BARRIER_MAX_HOLD,
                                ));
                            }
                            if let Some(tx) = done {
                                let _ = tx.send(res);
                            }
                            for raw in media_stream.drain_send_packets(now, 64) {
                                if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                                    push_paced_pkt(&mut paced_tx, true, pkt);
                                }
                            }
                            flush_paced_tx_if_due(&socket, remote, &mut paced_tx, &mut next_pace_at, &mut last_tx).await;
                        }
                        Some(NoiseCmd::ResetMediaStream) => {
                            media_stream = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
                            fec_rx = FecReassembler::new();
                            reliable_barrier = None;
                            paced_tx.clear();
                            next_pace_at = None;
                        }
                        Some(NoiseCmd::RecordPeerPacketLoss) => {
                            fec_selector.record_packet_loss(Instant::now());
                        }
                        Some(NoiseCmd::Keepalive) => {
                            let now = Instant::now();
                            let body = if has_media_channel {
                                cipher.rx_loss_permille(now).to_be_bytes().to_vec()
                            } else {
                                Vec::new()
                            };
                            if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_KEEPALIVE, &body) {
                                let _ = socket.send_to(&pkt, remote).await;
                                last_tx = now;
                                if has_media_channel {
                                    last_telemetry_tx = now;
                                }
                            }
                        }
                        Some(NoiseCmd::Close) | None => {
                            closing = true;
                            if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_CLOSE, &[]) {
                                let _ = socket.send_to(&pkt, remote).await;
                            }
                            break;
                        }
                    }
                }
                recv_res = socket.recv_from(&mut rx_buf) => {
                    match recv_res {
                        Ok((n, src)) => {
                            if src != remote && src.port() != remote.port() {
                                continue;
                            }
                            let now = Instant::now();
                            let Ok((inner_type, body)) = cipher.decrypt_packet(&rx_buf[..n], now) else {
                                continue;
                            };
                            last_rx = now;
                            match inner_type {
                                NOISE_INNER_REL_DATA => {
                                    if let Some(frame) = RelDataFrame::decode(&body) {
                                        let sid = frame.stream_id;
                                        if sid == NOISE_STREAM_CONTROL_OR_DIR {
                                            if ctrl_stream.on_data(frame).is_ok() {
                                                while let Some(msg) = ctrl_stream.pop_message() {
                                                    if let Err(mpsc::error::TrySendError::Full(m)) =
                                                        ctrl_in_tx.try_send(msg)
                                                    {
                                                        let _ = tokio::time::timeout(
                                                            Duration::from_millis(200),
                                                            ctrl_in_tx.send(m),
                                                        )
                                                        .await;
                                                    }
                                                }
                                            }
                                            let loss_pm = cipher.rx_loss_permille(now);
                                            if let Some(ack) = ctrl_stream.take_ack_if_dirty(loss_pm) {
                                                if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_ACK, &ack.encode()) {
                                                    let _ = socket.send_to(&pkt, remote).await;
                                                    last_tx = now;
                                                }
                                            }
                                        } else if sid == NOISE_STREAM_RELIABLE_MEDIA {
                                            if media_stream.on_data(frame).is_ok() {
                                                if let Some(ref mtx) = media_in_tx {
                                                    while let Some(msg) = media_stream.pop_message() {
                                                        if let Err(mpsc::error::TrySendError::Full(m)) =
                                                            mtx.try_send(msg)
                                                        {
                                                            let _ = tokio::time::timeout(
                                                                Duration::from_millis(200),
                                                                mtx.send(m),
                                                            )
                                                            .await;
                                                        }
                                                    }
                                                }
                                            }
                                            let loss_pm = cipher.rx_loss_permille(now);
                                            if let Some(ack) = media_stream.take_ack_if_dirty(loss_pm) {
                                                if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_ACK, &ack.encode()) {
                                                    let _ = socket.send_to(&pkt, remote).await;
                                                    last_tx = now;
                                                }
                                            }
                                        }
                                    }
                                }
                                NOISE_INNER_REL_ACK => {
                                    if let Some(ack) = RelAckFrame::decode(&body) {
                                        if ack.stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                            let fast = ctrl_stream.on_ack(ack, now);
                                            for raw in fast {
                                                if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                                                    let _ = socket.send_to(&pkt, remote).await;
                                                    last_tx = now;
                                                }
                                            }
                                        } else if ack.stream_id == NOISE_STREAM_RELIABLE_MEDIA {
                                            let fast = media_stream.on_ack(ack, now);
                                            clear_barrier_if_done(&mut reliable_barrier, &media_stream, now);
                                            if !fast.is_empty() {
                                                for raw in fast {
                                                    if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                                                        push_paced_pkt(&mut paced_tx, true, pkt);
                                                    }
                                                }
                                                flush_paced_tx_if_due(&socket, remote, &mut paced_tx, &mut next_pace_at, &mut last_tx).await;
                                            }
                                        }
                                    }
                                }
                                NOISE_INNER_MEDIA_DGRAM => {
                                    if let Some(ref mtx) = media_in_tx {
                                        if let Some(msg) = fec_rx.push_datagram(&body, now) {
                                            let _ = mtx.try_send(msg.to_vec());
                                        }
                                    }
                                }
                                NOISE_INNER_KEEPALIVE => {
                                    if body.len() >= 2 {
                                        reported_e2e_loss_pm = u16::from_be_bytes([body[0], body[1]]);
                                    }
                                }
                                NOISE_INNER_CLOSE => {
                                    closing = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Err(e) => {
                            if crate::lan::is_ignorable_udp_probe_error(&e) {
                                continue;
                            }
                            break;
                        }
                    }
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    if now.saturating_duration_since(last_rx) >= NOISE_IDLE_TIMEOUT {
                        if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_CLOSE, &[]) {
                            let _ = socket.send_to(&pkt, remote).await;
                        }
                        break;
                    }
                    // Drain queued chunks + RTO retransmits.
                    let mut c_out = ctrl_stream.drain_send_packets(now, 32);
                    c_out.extend(ctrl_stream.collect_retransmits(now, 32));
                    for raw in c_out {
                        if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                            let _ = socket.send_to(&pkt, remote).await;
                            last_tx = now;
                        }
                    }
                    let mut m_out = media_stream.drain_send_packets(now, 48);
                    m_out.extend(media_stream.collect_retransmits(now, 48));
                    clear_barrier_if_done(&mut reliable_barrier, &media_stream, now);
                    if !m_out.is_empty() {
                        for raw in m_out {
                            if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_DATA, &raw) {
                                push_paced_pkt(&mut paced_tx, true, pkt);
                            }
                        }
                        flush_paced_tx_if_due(&socket, remote, &mut paced_tx, &mut next_pace_at, &mut last_tx).await;
                    }
                    let loss_pm = cipher.rx_loss_permille(now);
                    if let Some(ack) = ctrl_stream.take_ack_if_dirty(loss_pm) {
                        if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_ACK, &ack.encode()) {
                            let _ = socket.send_to(&pkt, remote).await;
                            last_tx = now;
                        }
                    }
                    if let Some(ack) = media_stream.take_ack_if_dirty(loss_pm) {
                        if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_REL_ACK, &ack.encode()) {
                            let _ = socket.send_to(&pkt, remote).await;
                            last_tx = now;
                        }
                    }
                    if has_media_channel
                        && now.saturating_duration_since(last_telemetry_tx) >= NOISE_TELEMETRY_INTERVAL
                    {
                        let body = loss_pm.to_be_bytes();
                        if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_KEEPALIVE, &body) {
                            let _ = socket.send_to(&pkt, remote).await;
                            last_telemetry_tx = now;
                            last_tx = now;
                        }
                    } else if now.saturating_duration_since(last_tx) >= NOISE_KEEPALIVE_INTERVAL {
                        if let Ok(pkt) = send_encrypted(&socket, &mut cipher, NOISE_INNER_KEEPALIVE, &[]) {
                            let _ = socket.send_to(&pkt, remote).await;
                            last_tx = now;
                        }
                    }
                }
            }
        }

        let _ = closing;
        let _ = closed_tx_task.send(true);
    });

    (
        NoiseSessionShared {
            cmd_tx,
            closed_tx,
            closed_rx,
        },
        handle,
    )
}

fn parse_relay_reply_if_matches(bytes: &[u8]) -> Option<RelayReply> {
    if bytes.len() >= 6 && bytes[0..2] == RELAY_REPLY_MAGIC {
        RelayReply::decode(bytes).ok()
    } else {
        None
    }
}

/// Dual-channel (`Control` + `Media`) single-port `Noise-IKpsk2` true 0-RTT UDP transport.
pub struct NoiseUdpTransport {
    shared: NoiseSessionShared,
    _actor: tokio::task::JoinHandle<()>,
    config: TransportConnectConfig,
    initial_control_status: RelayStatus,
    initial_peer_conn_id: Option<u64>,
    media_conn_id_override: AtomicU64,
    ctrl_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    media_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    media_open: AtomicBool,
    media_closed_tx: watch::Sender<bool>,
    _media_closed_rx: watch::Receiver<bool>,
    media_init_lock: Mutex<()>,
    ctrl_stall: Arc<StallTracker>,
    media_stall: Arc<StallTracker>,
}

impl NoiseUdpTransport {
    /// Connects `Channel::Control` over single-port Noise-IKpsk2 UDP (0-RTT on single/warm addr).
    pub async fn connect_control(config: TransportConnectConfig) -> Result<Self, TransportError> {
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
        let can_early = reg_bytes.len() <= NOISE_INIT_MAX_EARLY_PAYLOAD;
        let (outcome, sent_early) = connect_noise_endpoint(
            &config.endpoint,
            if can_early { &reg_bytes } else { &[] },
            false,
            NOISE_HANDSHAKE_TIMEOUT,
        )
        .await?;
        let early_resp = outcome.early_resp.clone();

        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(512);
        let (media_in_tx, media_in_rx) = mpsc::channel::<Vec<u8>>(256);
        let (shared, actor) = spawn_noise_session_actor(
            outcome,
            config.fec_mode,
            ctrl_in_tx,
            Some(media_in_tx),
        );

        let reply = if sent_early && !early_resp.is_empty() {
            RelayReply::decode(&early_resp)?
        } else {
            let (tx, rx) = oneshot::channel();
            shared
                .cmd_tx
                .send(NoiseCmd::SendReliable {
                    stream_id: NOISE_STREAM_CONTROL_OR_DIR,
                    data: reg_bytes,
                    done: Some(tx),
                })
                .await
                .map_err(|_| TransportError::Closed)?;
            rx.await.map_err(|_| TransportError::Closed)??;
            let raw = tokio::time::timeout(NOISE_HANDSHAKE_TIMEOUT, ctrl_in_rx.recv())
                .await
                .map_err(|_| TransportError::Timeout {
                    stage: "noise_udp_register_reply",
                    timeout_ms: NOISE_HANDSHAKE_TIMEOUT.as_millis() as u64,
                })?
                .ok_or(TransportError::Closed)?;
            RelayReply::decode(&raw)?
        };

        match reply.status {
            RelayStatus::AuthRejected => {
                let _ = shared.cmd_tx.send(NoiseCmd::Close).await;
                return Err(TransportError::RelayAuthRejected {
                    reason: reply.reason,
                });
            }
            RelayStatus::PeerPaired | RelayStatus::RegisteredWaiting => {}
            other => {
                let _ = shared.cmd_tx.send(NoiseCmd::Close).await;
                return Err(TransportError::UnexpectedRelayStatus {
                    status: other,
                    reason: reply.reason,
                });
            }
        }

        let initial_peer_conn_id = reply.peer_conn_id();
        let (media_closed_tx, media_closed_rx) = watch::channel(true);

        Ok(Self {
            shared,
            _actor: actor,
            config,
            initial_control_status: reply.status,
            initial_peer_conn_id,
            media_conn_id_override: AtomicU64::new(initial_peer_conn_id.unwrap_or(0)),
            ctrl_rx: Mutex::new(ctrl_in_rx),
            media_rx: Mutex::new(media_in_rx),
            media_open: AtomicBool::new(false),
            media_closed_tx,
            _media_closed_rx: media_closed_rx,
            media_init_lock: Mutex::new(()),
            ctrl_stall: Arc::new(StallTracker::new()),
            media_stall: Arc::new(StallTracker::new()),
        })
    }
}

impl Drop for NoiseUdpTransport {
    fn drop(&mut self) {
        let _ = self.shared.cmd_tx.try_send(NoiseCmd::Close);
    }
}

#[async_trait]
impl Transport for NoiseUdpTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::NoiseUdp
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
        self.media_conn_id_override.store(conn_id, Ordering::Release);
    }

    fn is_media_open(&self) -> bool {
        self.media_open.load(Ordering::Acquire)
    }

    async fn open_media(&self) -> Result<(), TransportError> {
        let _guard = self.media_init_lock.lock().await;
        if self.media_open.load(Ordering::Acquire) {
            return Ok(());
        }
        let media_conn_id = {
            let ov = self.media_conn_id_override.load(Ordering::Acquire);
            if ov != 0 {
                ov
            } else {
                self.config.conn_id
            }
        };
        let reg = RelayRegisterPacket {
            role: self.config.role,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: self.config.room_id.clone(),
                relay_token: self.config.endpoint.relay_token.clone(),
                conn_id: media_conn_id,
            },
        };
        let reg_bytes = reg.encode()?;

        let (done_tx, done_rx) = oneshot::channel();
        self.shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_RELIABLE_MEDIA,
                data: reg_bytes,
                done: Some(done_tx),
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        done_rx.await.map_err(|_| TransportError::Closed)??;

        // Wait for the server's initial MediaBind reply routed on stream 1.
        let mut mrx = self.media_rx.lock().await;
        let reply = tokio::time::timeout(NOISE_HANDSHAKE_TIMEOUT, async {
            loop {
                let raw = mrx.recv().await.ok_or(TransportError::Closed)?;
                if let Some(r) = parse_relay_reply_if_matches(&raw) {
                    return Ok::<_, TransportError>(r);
                }
            }
        })
        .await
        .map_err(|_| TransportError::Timeout {
            stage: "noise_udp_media_reply",
            timeout_ms: NOISE_HANDSHAKE_TIMEOUT.as_millis() as u64,
        })??;
        drop(mrx);

        match reply.status {
            RelayStatus::MediaBound | RelayStatus::RegisteredWaiting | RelayStatus::PeerPaired => {
                self.media_open.store(true, Ordering::Release);
                let _ = self.media_closed_tx.send(false);
                Ok(())
            }
            RelayStatus::AuthRejected => Err(TransportError::RelayAuthRejected {
                reason: reply.reason,
            }),
            other => Err(TransportError::UnexpectedRelayStatus {
                status: other,
                reason: reply.reason,
            }),
        }
    }

    async fn close_media(&self) -> Result<(), TransportError> {
        let _guard = self.media_init_lock.lock().await;
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);
        let _ = self.shared.cmd_tx.send(NoiseCmd::ResetMediaStream).await;
        Ok(())
    }

    async fn send(&self, channel: Channel, bytes: &[u8]) -> Result<SendMetrics, TransportError> {
        let started = Instant::now();
        let (stream_id, tracker) = match channel {
            Channel::Control => (NOISE_STREAM_CONTROL_OR_DIR, &self.ctrl_stall),
            Channel::Media => {
                if !self.media_open.load(Ordering::Acquire) {
                    return Err(TransportError::MediaNotOpen);
                }
                (NOISE_STREAM_RELIABLE_MEDIA, &self.media_stall)
            }
        };
        let (tx, rx) = oneshot::channel();
        self.shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id,
                data: bytes.to_vec(),
                done: Some(tx),
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        rx.await.map_err(|_| TransportError::Closed)??;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        tracker.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    async fn send_media_unreliable(
        &self,
        record: &[u8],
        high_redundancy: bool,
    ) -> Result<SendMetrics, TransportError> {
        if !self.media_open.load(Ordering::Acquire) {
            return Err(TransportError::MediaNotOpen);
        }
        let started = Instant::now();
        let (tx, rx) = oneshot::channel();
        self.shared
            .cmd_tx
            .send(NoiseCmd::SendMediaDgram {
                payload: Bytes::copy_from_slice(record),
                high_redundancy,
                done: Some(tx),
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        rx.await.map_err(|_| TransportError::Closed)??;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.media_stall.record(elapsed_ms);
        Ok(SendMetrics {
            send_stall_ms: elapsed_ms,
        })
    }

    async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
        match channel {
            Channel::Control => {
                let mut rx = self.ctrl_rx.lock().await;
                let mut closed_rx = self.shared.closed_rx.clone();
                loop {
                    tokio::select! {
                        biased;
                        msg = rx.recv() => {
                            let Some(raw) = msg else {
                                return Err(TransportError::Closed);
                            };
                            if raw.is_empty() {
                                continue;
                            }
                            if let Some(reply) = parse_relay_reply_if_matches(&raw) {
                                return Ok(TransportMessage::RelayNotice(reply));
                            }
                            return Ok(TransportMessage::WireRecord(Bytes::from(raw)));
                        }
                        _ = wait_watch_true(&mut closed_rx) => {
                            return Err(TransportError::Closed);
                        }
                    }
                }
            }
            Channel::Media => {
                if !self.media_open.load(Ordering::Acquire) {
                    return Err(TransportError::MediaNotOpen);
                }
                let mut rx = self.media_rx.lock().await;
                let mut closed_rx = self.shared.closed_rx.clone();
                let mut media_closed = self.media_closed_tx.subscribe();
                tokio::select! {
                    biased;
                    msg = rx.recv() => {
                        let Some(raw) = msg else {
                            return Err(TransportError::Closed);
                        };
                        Ok(TransportMessage::WireRecord(Bytes::from(raw)))
                    }
                    _ = wait_watch_true(&mut media_closed) => Err(TransportError::MediaNotOpen),
                    _ = wait_watch_true(&mut closed_rx) => Err(TransportError::Closed),
                }
            }
        }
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

    fn notify_media_packet_loss(&self) {
        let _ = self.shared.cmd_tx.try_send(NoiseCmd::RecordPeerPacketLoss);
    }

    async fn send_keepalive(&self) -> Result<(), TransportError> {
        self.shared
            .cmd_tx
            .send(NoiseCmd::Keepalive)
            .await
            .map_err(|_| TransportError::Closed)
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.media_open.store(false, Ordering::Release);
        let _ = self.media_closed_tx.send(true);
        let _ = self.shared.closed_tx.send(true);
        let _ = self.shared.cmd_tx.send(NoiseCmd::Close).await;
        Ok(())
    }
}

/// True 0-RTT directory channel multiplexed on the exact same single UDP port (`NOISE_DIR_EARLY_PREFIX`).
pub struct NoiseUdpDirectoryChannel {
    shared: NoiseSessionShared,
    _actor: tokio::task::JoinHandle<()>,
    rx: mpsc::Receiver<Vec<u8>>,
}

impl NoiseUdpDirectoryChannel {
    /// Executes a single-shot directory RPC (`list_hosts`, `get_geo_policy`, `set_geo_policy`)
    /// inside `PKT_INIT_0RTT` (`0x10`) and receives the JSON reply inside `PKT_INIT_RESP` (`0x11`).
    pub async fn request_once_0rtt(
        endpoint: &RelayEndpointConfig,
        req_json: &str,
        timeout: Duration,
    ) -> Result<String, TransportError> {
        let mut early = Vec::with_capacity(NOISE_DIR_EARLY_PREFIX.len() + req_json.len());
        early.extend_from_slice(NOISE_DIR_EARLY_PREFIX);
        early.extend_from_slice(req_json.as_bytes());
        let fits_early = early.len() <= NOISE_INIT_MAX_EARLY_PAYLOAD;
        let (outcome, sent_early) = connect_noise_endpoint(
            endpoint,
            if fits_early { &early } else { &[] },
            fits_early,
            timeout,
        )
        .await?;
        if sent_early && !outcome.early_resp.is_empty() {
            return String::from_utf8(outcome.early_resp)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")));
        }
        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (shared, _actor) = spawn_noise_session_actor(
            outcome,
            core_proto::FecMode::Off,
            ctrl_in_tx,
            None,
        );
        let (tx, rx) = oneshot::channel();
        shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_CONTROL_OR_DIR,
                data: early,
                done: Some(tx),
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        rx.await.map_err(|_| TransportError::Closed)??;
        let raw = tokio::time::timeout(timeout, ctrl_in_rx.recv())
            .await
            .map_err(|_| TransportError::Timeout {
                stage: "noise_udp_dir_rpc",
                timeout_ms: timeout.as_millis() as u64,
            })?
            .ok_or(TransportError::Closed)?;
        let _ = shared.cmd_tx.send(NoiseCmd::Close).await;
        String::from_utf8(raw)
            .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))
    }

    /// Opens a persistent Noise-UDP directory stream (`announce_host` or `watch_directory`),
    /// sending `initial_req_json` in 0-RTT when it fits within `960B`, and returns `(channel, first_reply_json)`.
    pub async fn connect_stream_0rtt(
        endpoint: &RelayEndpointConfig,
        initial_req_json: &str,
        timeout: Duration,
    ) -> Result<(Self, String), TransportError> {
        let mut early = Vec::with_capacity(NOISE_DIR_EARLY_PREFIX.len() + initial_req_json.len());
        early.extend_from_slice(NOISE_DIR_EARLY_PREFIX);
        early.extend_from_slice(initial_req_json.as_bytes());
        let fits_early = early.len() <= NOISE_INIT_MAX_EARLY_PAYLOAD;
        let (outcome, sent_early) = connect_noise_endpoint(
            endpoint,
            if fits_early { &early } else { &[] },
            fits_early,
            timeout,
        )
        .await?;
        let early_resp = outcome.early_resp.clone();
        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(128);
        let (shared, actor) = spawn_noise_session_actor(
            outcome,
            core_proto::FecMode::Off,
            ctrl_in_tx,
            None,
        );

        let first_reply = if sent_early && !early_resp.is_empty() {
            String::from_utf8(early_resp)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?
        } else {
            let (tx, rx) = oneshot::channel();
            shared
                .cmd_tx
                .send(NoiseCmd::SendReliable {
                    stream_id: NOISE_STREAM_CONTROL_OR_DIR,
                    data: early,
                    done: Some(tx),
                })
                .await
                .map_err(|_| TransportError::Closed)?;
            rx.await.map_err(|_| TransportError::Closed)??;
            let raw = tokio::time::timeout(timeout, ctrl_in_rx.recv())
                .await
                .map_err(|_| TransportError::Timeout {
                    stage: "noise_udp_dir_stream",
                    timeout_ms: timeout.as_millis() as u64,
                })?
                .ok_or(TransportError::Closed)?;
            String::from_utf8(raw)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?
        };

        Ok((
            Self {
                shared,
                _actor: actor,
                rx: ctrl_in_rx,
            },
            first_reply,
        ))
    }

    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<(), TransportError> {
        let s = text.into();
        let mut msg = Vec::with_capacity(NOISE_DIR_EARLY_PREFIX.len() + s.len());
        msg.extend_from_slice(NOISE_DIR_EARLY_PREFIX);
        msg.extend_from_slice(s.as_bytes());
        let (tx, rx) = oneshot::channel();
        self.shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_CONTROL_OR_DIR,
                data: msg,
                done: Some(tx),
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        rx.await.map_err(|_| TransportError::Closed)?
    }

    pub async fn recv_text(&mut self) -> Result<Option<String>, TransportError> {
        let mut closed_rx = self.shared.closed_rx.clone();
        loop {
            tokio::select! {
                biased;
                msg = self.rx.recv() => {
                    let Some(raw) = msg else {
                        return Ok(None);
                    };
                    if raw.is_empty() {
                        continue;
                    }
                    let txt = String::from_utf8(raw)
                        .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")))?;
                    return Ok(Some(txt));
                }
                _ = wait_watch_true(&mut closed_rx) => return Ok(None),
            }
        }
    }

    pub async fn close(&mut self) {
        let _ = self.shared.closed_tx.send(true);
        let _ = self.shared.cmd_tx.send(NoiseCmd::Close).await;
    }
}
