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
    NOISE_INNER_REL_DATA, NOISE_MEDIA_MAX_DGRAM_BYTES, NOISE_NO_DGRAM_CAP_TAG,
    NOISE_STREAM_CONTROL_OR_DIR, NOISE_STREAM_RELIABLE_MEDIA, NOISE_UDP_MAX_PACKET_BYTES,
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
const NOISE_WARM_FALLBACK_DELAY: Duration = Duration::from_millis(1200);
const NOISE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const NOISE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const NOISE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const NOISE_ACTOR_TICK: Duration = Duration::from_millis(15);
const NOISE_MAX_DATAGRAM_RX: usize = 2048;
const NOISE_TX_PACE_PPS: f64 = 6_000.0;
const NOISE_TX_BURST_CAP: f64 = 96.0;
const MAX_PACED_RELIABLE_PKTS: usize = 512;
const MAX_PACED_DGRAM_PKTS: usize = 512;
const NOISE_TELEMETRY_INTERVAL: Duration = Duration::from_secs(1);
const NOISE_RELIABLE_BARRIER_MIN_HOLD: Duration = Duration::from_millis(400);
const NOISE_MAX_CONSECUTIVE_SEND_ERRORS: u32 = 16;

#[inline]
fn wrapping_seq_ge(a: u32, b: u32) -> bool {
    a != 0 && b != 0 && (a == b || a.wrapping_sub(b) < (u32::MAX / 2))
}

#[inline]
fn reliable_barrier_hold(stream: &ReliableStreamEndpoint) -> Duration {
    NOISE_RELIABLE_BARRIER_MIN_HOLD
        .max(stream.rto().saturating_mul(2))
        .min(Duration::from_millis(600))
}

struct PacedPlaintextPkt {
    inner_type: u8,
    body: Bytes,
    enqueued_at: Instant,
}

/// Elapsed-time token-bucket pacer preventing Windows 15.6ms timer resolution from capping
/// throughput to ~3.3 Mbps while smoothing IDR micro-bursts.
struct TxTokenBucket {
    tokens: f64,
    last_refill: Instant,
    pps: f64,
    burst: f64,
}

impl TxTokenBucket {
    fn new(pps: f64, burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            last_refill: now,
            pps,
            burst,
        }
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last_refill).as_secs_f64();
        if dt > 0.0 {
            self.tokens = (self.tokens + dt * self.pps).min(self.burst);
            self.last_refill = now;
        }
    }

    fn try_consume(&mut self) -> bool {
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn delay_until_next_token(&self) -> Duration {
        if self.tokens >= 1.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(((1.0 - self.tokens) / self.pps).max(0.000_25))
        }
    }

    fn estimated_backlog_ms(&self, queued_pkts: usize) -> u64 {
        if queued_pkts as f64 <= self.tokens {
            0
        } else {
            let deficit = queued_pkts as f64 - self.tokens.max(0.0);
            ((deficit / self.pps) * 1000.0).ceil() as u64
        }
    }
}

fn push_paced_dgram(queue: &mut VecDeque<PacedPlaintextPkt>, pkt: PacedPlaintextPkt) {
    if queue.len() >= MAX_PACED_DGRAM_PKTS {
        // Unencrypted plaintext drop: consumes zero tx_nonce so RxLossTracker never sees fake loss.
        queue.pop_front();
    }
    queue.push_back(pkt);
}

fn push_paced_reliable(queue: &mut VecDeque<PacedPlaintextPkt>, inner_type: u8, raw: Vec<u8>, now: Instant) {
    if queue.len() >= MAX_PACED_RELIABLE_PKTS {
        return;
    }
    queue.push_back(PacedPlaintextPkt {
        inner_type,
        body: Bytes::from(raw),
        enqueued_at: now,
    });
}

fn record_send_outcome(res: std::io::Result<usize>, consecutive_errs: &mut u32) -> bool {
    match res {
        Ok(_) => {
            *consecutive_errs = 0;
            false
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || crate::lan::is_ignorable_udp_probe_error(&e) =>
        {
            false
        }
        Err(_) => {
            *consecutive_errs = consecutive_errs.saturating_add(1);
            *consecutive_errs >= NOISE_MAX_CONSECUTIVE_SEND_ERRORS
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_plaintext_now(
    socket: &UdpSocket,
    remote: SocketAddr,
    cipher: &mut NoiseDataCipher,
    scratch: &mut Vec<u8>,
    inner_type: u8,
    body: &[u8],
    last_tx: &mut Instant,
    consecutive_send_errs: &mut u32,
) -> bool {
    if cipher.encrypt_packet_into(inner_type, body, scratch).is_ok() {
        let now = Instant::now();
        let fatal = record_send_outcome(socket.send_to(scratch, remote).await, consecutive_send_errs);
        *last_tx = now;
        return fatal;
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn flush_paced_tx(
    socket: &UdpSocket,
    remote: SocketAddr,
    cipher: &mut NoiseDataCipher,
    scratch: &mut Vec<u8>,
    rel_queue: &mut VecDeque<PacedPlaintextPkt>,
    dgram_queue: &mut VecDeque<PacedPlaintextPkt>,
    bucket: &mut TxTokenBucket,
    next_pace_at: &mut Option<tokio::time::Instant>,
    last_tx: &mut Instant,
    media_stall: Option<&Arc<StallTracker>>,
    consecutive_send_errs: &mut u32,
) -> bool {
    let now = Instant::now();
    bucket.refill(now);
    let mut fatal = false;
    while !(rel_queue.is_empty() && dgram_queue.is_empty()) && bucket.try_consume() {
        // Priority: drain reliable Stream-1 frames ahead of unreliable media datagrams.
        let pkt = match rel_queue.pop_front() {
            Some(p) => p,
            None => match dgram_queue.pop_front() {
                Some(p) => p,
                None => break,
            },
        };
        if let Some(tracker) = media_stall {
            let wait_ms = now.saturating_duration_since(pkt.enqueued_at).as_millis() as u64;
            if wait_ms > 0 {
                tracker.record(wait_ms);
            }
        }
        // Encrypt only immediately before send_to so dropped/evicted packets never burn tx_nonce.
        if cipher.encrypt_packet_into(pkt.inner_type, &pkt.body, scratch).is_ok() {
            if record_send_outcome(socket.send_to(scratch, remote).await, consecutive_send_errs) {
                fatal = true;
                break;
            }
            *last_tx = now;
        }
    }
    if rel_queue.is_empty() && dgram_queue.is_empty() {
        *next_pace_at = None;
    } else {
        *next_pace_at = Some(tokio::time::Instant::now() + bucket.delay_until_next_token());
    }
    fatal
}

fn drain_stream_to_channel(
    stream: &mut ReliableStreamEndpoint,
    tx: &mpsc::Sender<Vec<u8>>,
) {
    while let Some(msg) = stream.pop_message() {
        match tx.try_send(msg) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(m)) => {
                stream.push_front_message(m);
                break;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Copy)]
struct CachedLiveAddr {
    addr: SocketAddr,
    updated_at: Instant,
    smoothed_rtt: Duration,
}

fn live_addr_cache() -> &'static StdMutex<HashMap<String, CachedLiveAddr>> {
    static CACHE: OnceLock<StdMutex<HashMap<String, CachedLiveAddr>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn get_cached_live_addr(key: &str) -> Option<CachedLiveAddr> {
    let now = Instant::now();
    let mut map = live_addr_cache().lock().unwrap();
    match map.get(key).copied() {
        Some(entry) if now.saturating_duration_since(entry.updated_at) < NOISE_ADDR_CACHE_TTL => {
            Some(entry)
        }
        Some(_) => {
            map.remove(key);
            None
        }
        None => None,
    }
}

fn set_cached_live_addr(key: &str, addr: SocketAddr, measured_rtt: Duration) {
    let sample = measured_rtt.clamp(Duration::from_millis(20), Duration::from_millis(5000));
    let now = Instant::now();
    let mut map = live_addr_cache().lock().unwrap();
    if map.len() >= 128 && !map.contains_key(key) {
        map.retain(|_, entry| now.saturating_duration_since(entry.updated_at) < NOISE_ADDR_CACHE_TTL);
        if map.len() >= 128 {
            map.clear();
        }
    }
    let smoothed_rtt = match map.get(key).copied() {
        Some(prev)
            if prev.addr == addr
                && now.saturating_duration_since(prev.updated_at) < NOISE_ADDR_CACHE_TTL =>
        {
            if sample > prev.smoothed_rtt {
                prev.smoothed_rtt / 2 + sample / 2
            } else {
                (prev.smoothed_rtt.saturating_mul(3) + sample) / 4
            }
        }
        _ => sample,
    };
    map.insert(
        key.to_owned(),
        CachedLiveAddr {
            addr,
            updated_at: now,
            smoothed_rtt,
        },
    );
}

fn clear_cached_live_addr(key: &str) {
    live_addr_cache().lock().unwrap().remove(key);
}

fn handshake_retry_delays(hint_rtt: Option<Duration>) -> [Duration; 3] {
    let base = hint_rtt
        .map(|r| r.mul_f64(2.5))
        .unwrap_or(Duration::from_millis(900))
        .clamp(Duration::from_millis(500), Duration::from_millis(2500));
    [
        base,
        base.saturating_mul(2).min(Duration::from_millis(4500)),
        base.saturating_mul(3).min(Duration::from_millis(6500)),
    ]
}

pub(crate) async fn resolve_noise_addrs(addr_str: &str) -> Result<Vec<SocketAddr>, TransportError> {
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

pub(crate) fn extract_noise_key_and_addr(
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
    used_early_payload: bool,
    rtt: Duration,
}

async fn handshake_single_addr(
    remote: SocketAddr,
    server_pub: [u8; 32],
    psk: [u8; 32],
    early_payload: Vec<u8>,
    allow_early_on_retry: bool,
    hint_rtt: Option<Duration>,
    timeout: Duration,
) -> Result<HandshakeOutcome, TransportError> {
    let socket = bind_udp_for_remote(remote).await?;
    let retries = handshake_retry_delays(hint_rtt);
    let mut attempts: Vec<(NoiseClientPending, bool, tokio::time::Instant)> =
        Vec::with_capacity(retries.len() + 1);
    let (pending, init_pkt) = initiate_0rtt(
        &server_pub,
        &psk,
        random_session_id(),
        unix_now_ms(),
        &early_payload,
    )?;
    let started = tokio::time::Instant::now();
    socket.send_to(&init_pkt, remote).await?;
    attempts.push((pending, !early_payload.is_empty(), started));

    let deadline = started + timeout;
    let mut retry_idx = 0usize;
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
                for (pending, carried_early, sent_at) in &attempts {
                    if let Ok((keys, _srv_ts, early_resp)) =
                        pending.complete_handshake(&rx_buf[..n])
                    {
                        let rtt = tokio::time::Instant::now().saturating_duration_since(*sent_at);
                        return Ok(HandshakeOutcome {
                            socket,
                            remote: src,
                            keys,
                            early_resp,
                            used_early_payload: *carried_early,
                            rtt,
                        });
                    }
                }
            }
            Ok(Err(e)) => {
                if crate::lan::is_ignorable_udp_probe_error(&e) {
                    continue;
                }
                return Err(TransportError::Io(e));
            }
            Err(_) => {
                if retry_idx < retries.len() {
                    retry_idx += 1;
                    // Fresh ephemeral key & timestamp on each retry so server replay cache never drops retries.
                    // Non-idempotent callers omit early_payload on retries to avoid duplicate registration kicks.
                    let retry_early: &[u8] = if allow_early_on_retry {
                        early_payload.as_slice()
                    } else {
                        &[]
                    };
                    let (retry_pending, retry_pkt) = initiate_0rtt(
                        &server_pub,
                        &psk,
                        random_session_id(),
                        unix_now_ms(),
                        retry_early,
                    )?;
                    let sent_at = tokio::time::Instant::now();
                    let _ = socket.send_to(&retry_pkt, remote).await;
                    if attempts.len() < 4 {
                        attempts.push((retry_pending, !retry_early.is_empty(), sent_at));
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
    allow_early_on_retry: bool,
    hint_rtt: Option<Duration>,
    timeout: Duration,
) -> Result<HandshakeOutcome, TransportError> {
    if addrs.len() == 1 {
        return handshake_single_addr(
            addrs[0],
            server_pub,
            psk,
            early_payload.to_vec(),
            allow_early_on_retry,
            hint_rtt,
            timeout,
        )
        .await;
    }

    let mut join_set: JoinSet<Result<HandshakeOutcome, TransportError>> = JoinSet::new();
    let mut last_err: Option<TransportError> = None;

    for (idx, &remote) in addrs.iter().enumerate() {
        let payload_copy = early_payload.to_vec();
        join_set.spawn(async move {
            handshake_single_addr(
                remote,
                server_pub,
                psk,
                payload_copy,
                allow_early_on_retry,
                hint_rtt,
                timeout,
            )
            .await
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
///   - When `allow_early_duplicates == true` (read-only directory ops), races `0x10` carrying `early_payload`.
///   - When `allow_early_duplicates == false` (Control/persistent dir registration), probes empty `0x10`
///     first and omits `early_payload` on retries so only the winning session registers.
async fn connect_noise_endpoint(
    endpoint: &RelayEndpointConfig,
    early_payload: &[u8],
    allow_early_duplicates: bool,
    timeout: Duration,
) -> Result<HandshakeOutcome, TransportError> {
    let (addr_str, server_pub, psk) = extract_noise_key_and_addr(endpoint)?;
    let addrs = resolve_noise_addrs(&addr_str).await?;
    let cached = get_cached_live_addr(&addr_str);

    if addrs.len() == 1 {
        let hint_rtt = cached.filter(|c| c.addr == addrs[0]).map(|c| c.smoothed_rtt);
        let out = handshake_single_addr(
            addrs[0],
            server_pub,
            psk,
            early_payload.to_vec(),
            allow_early_duplicates,
            hint_rtt,
            timeout,
        )
        .await?;
        set_cached_live_addr(&addr_str, out.remote, out.rtt);
        return Ok(out);
    }

    if let Some(entry) = cached {
        if addrs.contains(&entry.addr) {
            let warm_timeout = entry
                .smoothed_rtt
                .mul_f64(2.5)
                .clamp(NOISE_WARM_FALLBACK_DELAY, Duration::from_millis(3000))
                .min(timeout);
            match handshake_single_addr(
                entry.addr,
                server_pub,
                psk,
                early_payload.to_vec(),
                allow_early_duplicates,
                Some(entry.smoothed_rtt),
                warm_timeout,
            )
            .await
            {
                Ok(out) => {
                    set_cached_live_addr(&addr_str, out.remote, out.rtt);
                    return Ok(out);
                }
                Err(_) => {
                    clear_cached_live_addr(&addr_str);
                }
            }
        }
    }

    let race_payload = if allow_early_duplicates {
        early_payload
    } else {
        &[]
    };
    let out = race_happy_eyeballs_noise(
        &addrs,
        server_pub,
        psk,
        race_payload,
        allow_early_duplicates,
        None,
        timeout,
    )
    .await?;
    set_cached_live_addr(&addr_str, out.remote, out.rtt);
    Ok(out)
}

enum NoiseCmd {
    SendReliable {
        stream_id: u8,
        data: Vec<u8>,
        done: Option<oneshot::Sender<Result<u64, TransportError>>>,
    },
    SendMediaDgram {
        payload: Bytes,
        high_redundancy: bool,
        done: Option<oneshot::Sender<Result<u64, TransportError>>>,
    },
    ResetMediaStream {
        done: oneshot::Sender<()>,
    },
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
    media_open_flag: Arc<AtomicBool>,
    media_stall: Option<Arc<StallTracker>>,
) -> (NoiseSessionShared, tokio::task::JoinHandle<()>) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<NoiseCmd>(512);
    let (closed_tx, closed_rx) = watch::channel(false);
    let closed_tx_task = closed_tx.clone();

    let handle = tokio::spawn(async move {
        let HandshakeOutcome {
            socket,
            mut remote,
            keys,
            rtt,
            ..
        } = outcome;
        let mut cipher = NoiseDataCipher::new(keys);
        let mut ctrl_stream = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
        let mut media_stream = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        ctrl_stream.set_initial_rtt(rtt);
        media_stream.set_initial_rtt(rtt);
        let mut fec_rx = FecReassembler::new();
        let mut fec_selector = AdaptiveFecSelector::new(fec_mode);
        let mut msg_seq: u32 = 1;
        let mut last_rx = Instant::now();
        let mut last_tx = Instant::now();
        let mut last_telemetry_tx = Instant::now();
        let mut reported_e2e_loss_pm: u16 = 0;
#[derive(Clone, Copy)]
struct ReliableBarrier {
    trigger_seq: u32,
    last_seq: u32,
    deadline: Instant,
}

        let mut reliable_barrier: Option<ReliableBarrier> = None;
        let mut paced_reliable_tx: VecDeque<PacedPlaintextPkt> = VecDeque::new();
        let mut paced_dgram_tx: VecDeque<PacedPlaintextPkt> = VecDeque::new();
        let mut tx_bucket = TxTokenBucket::new(NOISE_TX_PACE_PPS, NOISE_TX_BURST_CAP, last_tx);
        let mut tx_scratch = Vec::with_capacity(NOISE_UDP_MAX_PACKET_BYTES);
        let mut next_pace_at: Option<tokio::time::Instant> = None;
        let mut consecutive_send_errs: u32 = 0;
        let mut rx_buf = vec![0u8; NOISE_MAX_DATAGRAM_RX];
        let mut tick = tokio::time::interval(NOISE_ACTOR_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let clear_barrier_if_done = |barrier: &mut Option<ReliableBarrier>,
                                     stream: &ReliableStreamEndpoint,
                                     paced_rel_empty: bool,
                                     now: Instant| {
            if let Some(b) = *barrier {
                let acked = stream.cum_acked_seq();
                if now >= b.deadline
                    || (acked != 0 && wrapping_seq_ge(acked, b.last_seq))
                    || (acked != 0
                        && wrapping_seq_ge(acked, b.trigger_seq)
                        && stream.queued_chunks() == 0
                        && stream.inflight_count() == 0
                        && paced_rel_empty)
                {
                    *barrier = None;
                }
            }
        };

        let mut closing = false;
        loop {
            tokio::select! {
                biased;
                _ = tick.tick() => {
                    let now = Instant::now();
                    if now.saturating_duration_since(last_rx) >= NOISE_IDLE_TIMEOUT {
                        let _ = send_plaintext_now(
                            &socket,
                            remote,
                            &mut cipher,
                            &mut tx_scratch,
                            NOISE_INNER_CLOSE,
                            &[],
                            &mut last_tx,
                            &mut consecutive_send_errs,
                        )
                        .await;
                        break;
                    }
                    // Retry draining any backpressured Control / Media messages before sending ACKs.
                    if ctrl_stream.has_ready_messages() {
                        drain_stream_to_channel(&mut ctrl_stream, &ctrl_in_tx);
                    }
                    if media_stream.has_ready_messages() {
                        if let Some(ref mtx) = media_in_tx {
                            drain_stream_to_channel(&mut media_stream, mtx);
                        }
                    }
                    // Drain queued chunks + RTO retransmits.
                    let mut c_out = ctrl_stream.drain_send_packets(now, 32);
                    c_out.extend(ctrl_stream.collect_retransmits(now, 32));
                    let mut fatal = false;
                    for raw in c_out {
                        if send_plaintext_now(
                            &socket,
                            remote,
                            &mut cipher,
                            &mut tx_scratch,
                            NOISE_INNER_REL_DATA,
                            &raw,
                            &mut last_tx,
                            &mut consecutive_send_errs,
                        )
                        .await
                        {
                            fatal = true;
                            break;
                        }
                    }
                    if fatal {
                        break;
                    }
                    let room = MAX_PACED_RELIABLE_PKTS.saturating_sub(paced_reliable_tx.len());
                    if room > 0 {
                        let drain_cap = room.min(192);
                        let mut m_out = media_stream.drain_send_packets(now, drain_cap);
                        let rem = room.saturating_sub(m_out.len()).min(48);
                        if rem > 0 {
                            m_out.extend(media_stream.collect_retransmits(now, rem));
                        }
                        for raw in m_out {
                            push_paced_reliable(&mut paced_reliable_tx, NOISE_INNER_REL_DATA, raw, now);
                        }
                    }
                    clear_barrier_if_done(
                        &mut reliable_barrier,
                        &media_stream,
                        paced_reliable_tx.is_empty(),
                        now,
                    );
                    if !(paced_reliable_tx.is_empty() && paced_dgram_tx.is_empty())
                        && flush_paced_tx(
                            &socket,
                            remote,
                            &mut cipher,
                            &mut tx_scratch,
                            &mut paced_reliable_tx,
                            &mut paced_dgram_tx,
                            &mut tx_bucket,
                            &mut next_pace_at,
                            &mut last_tx,
                            media_stall.as_ref(),
                            &mut consecutive_send_errs,
                        )
                        .await
                    {
                        break;
                    }
                    let loss_pm = cipher.rx_loss_permille(now);
                    if !ctrl_stream.has_ready_messages() {
                        if let Some(ack) = ctrl_stream.take_ack_if_dirty(loss_pm) {
                            if send_plaintext_now(
                                &socket,
                                remote,
                                &mut cipher,
                                &mut tx_scratch,
                                NOISE_INNER_REL_ACK,
                                &ack.encode(),
                                &mut last_tx,
                                &mut consecutive_send_errs,
                            )
                            .await
                            {
                                break;
                            }
                        }
                    }
                    if !media_stream.has_ready_messages() {
                        if let Some(ack) = media_stream.take_ack_if_dirty(loss_pm) {
                            if send_plaintext_now(
                                &socket,
                                remote,
                                &mut cipher,
                                &mut tx_scratch,
                                NOISE_INNER_REL_ACK,
                                &ack.encode(),
                                &mut last_tx,
                                &mut consecutive_send_errs,
                            )
                            .await
                            {
                                break;
                            }
                        }
                    }
                    let media_active = media_open_flag.load(Ordering::Acquire);
                    if media_active
                        && now.saturating_duration_since(last_telemetry_tx) >= NOISE_TELEMETRY_INTERVAL
                    {
                        let body = loss_pm.to_be_bytes();
                        if send_plaintext_now(
                            &socket,
                            remote,
                            &mut cipher,
                            &mut tx_scratch,
                            NOISE_INNER_KEEPALIVE,
                            &body,
                            &mut last_tx,
                            &mut consecutive_send_errs,
                        )
                        .await
                        {
                            break;
                        }
                        last_telemetry_tx = now;
                    } else if now.saturating_duration_since(last_tx) >= NOISE_KEEPALIVE_INTERVAL
                        && send_plaintext_now(
                            &socket,
                            remote,
                            &mut cipher,
                            &mut tx_scratch,
                            NOISE_INNER_KEEPALIVE,
                            &[],
                            &mut last_tx,
                            &mut consecutive_send_errs,
                        )
                        .await
                    {
                        break;
                    }
                }
                _ = async {
                    if let Some(dl) = next_pace_at {
                        tokio::time::sleep_until(dl).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if next_pace_at.is_some() => {
                    if flush_paced_tx(
                        &socket,
                        remote,
                        &mut cipher,
                        &mut tx_scratch,
                        &mut paced_reliable_tx,
                        &mut paced_dgram_tx,
                        &mut tx_bucket,
                        &mut next_pace_at,
                        &mut last_tx,
                        media_stall.as_ref(),
                        &mut consecutive_send_errs,
                    )
                    .await
                    {
                        break;
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        Some(NoiseCmd::SendReliable { stream_id, data, done }) => {
                            let now = Instant::now();
                            if stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                let res = ctrl_stream.queue_message(&data).map_err(TransportError::from);
                                if let Some(tx) = done {
                                    let _ = tx.send(res.map(|()| 0));
                                }
                                let mut fatal = false;
                                for raw in ctrl_stream.drain_send_packets(now, 64) {
                                    if send_plaintext_now(
                                        &socket,
                                        remote,
                                        &mut cipher,
                                        &mut tx_scratch,
                                        NOISE_INNER_REL_DATA,
                                        &raw,
                                        &mut last_tx,
                                        &mut consecutive_send_errs,
                                    )
                                    .await
                                    {
                                        fatal = true;
                                        break;
                                    }
                                }
                                if fatal {
                                    break;
                                }
                            } else {
                                let res = media_stream.queue_message(&data);
                                let queue_full_backpressure = matches!(
                                    &res,
                                    Err(core_proto::ProtoError::InvalidPayload(_))
                                );
                                if res.is_ok() && media_stream.queued_chunks() < 256 {
                                    let seq = media_stream.last_queued_seq();
                                    reliable_barrier = Some(ReliableBarrier {
                                        trigger_seq: seq,
                                        last_seq: seq,
                                        deadline: now + reliable_barrier_hold(&media_stream),
                                    });
                                }
                                let room = MAX_PACED_RELIABLE_PKTS.saturating_sub(paced_reliable_tx.len());
                                for raw in media_stream.drain_send_packets(now, room) {
                                    push_paced_reliable(&mut paced_reliable_tx, NOISE_INNER_REL_DATA, raw, now);
                                }
                                let est_backlog_ms = tx_bucket.estimated_backlog_ms(
                                    paced_reliable_tx.len() + paced_dgram_tx.len(),
                                );
                                if let Some(tx) = done {
                                    let reply = if queue_full_backpressure {
                                        Ok(1500)
                                    } else {
                                        res.map(|()| est_backlog_ms).map_err(TransportError::from)
                                    };
                                    let _ = tx.send(reply);
                                }
                                if flush_paced_tx(
                                    &socket,
                                    remote,
                                    &mut cipher,
                                    &mut tx_scratch,
                                    &mut paced_reliable_tx,
                                    &mut paced_dgram_tx,
                                    &mut tx_bucket,
                                    &mut next_pace_at,
                                    &mut last_tx,
                                    media_stall.as_ref(),
                                    &mut consecutive_send_errs,
                                )
                                .await
                                {
                                    break;
                                }
                            }
                        }
                        Some(NoiseCmd::SendMediaDgram { payload, high_redundancy, done }) => {
                            let now = Instant::now();
                            clear_barrier_if_done(
                                &mut reliable_barrier,
                                &media_stream,
                                paced_reliable_tx.is_empty(),
                                now,
                            );
                            let peer_loss = media_stream
                                .peer_rx_loss_permille()
                                .max(ctrl_stream.peer_rx_loss_permille())
                                .max(reported_e2e_loss_pm);
                            let parity_pct = fec_selector.select_parity_pct(peer_loss, high_redundancy, now);
                            if (reliable_barrier.is_none() || media_stream.queued_chunks() >= 256)
                                && payload.len() <= UDP_FEC_MAX_MSG_BYTES
                            {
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
                                            push_paced_dgram(
                                                &mut paced_dgram_tx,
                                                PacedPlaintextPkt {
                                                    inner_type: NOISE_INNER_MEDIA_DGRAM,
                                                    body: Bytes::from(shard),
                                                    enqueued_at: now,
                                                },
                                            );
                                        }
                                    }
                                    let est_backlog_ms = tx_bucket.estimated_backlog_ms(
                                        paced_reliable_tx.len() + paced_dgram_tx.len(),
                                    );
                                    if let Some(tx) = done {
                                        let _ = tx.send(Ok(est_backlog_ms));
                                    }
                                    if flush_paced_tx(
                                        &socket,
                                        remote,
                                        &mut cipher,
                                        &mut tx_scratch,
                                        &mut paced_reliable_tx,
                                        &mut paced_dgram_tx,
                                        &mut tx_bucket,
                                        &mut next_pace_at,
                                        &mut last_tx,
                                        media_stall.as_ref(),
                                        &mut consecutive_send_errs,
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                    continue;
                                }
                            }
                            // Oversized IDR (> 96 KiB) or behind an active reliable barrier: send ordered over stream 1.
                            // Fresh barriers (oversized IDR) set `trigger_seq` and `deadline`; redirected
                            // `<= 96 KiB` P-frames only advance `last_seq` so high-RTT streams never lock on Stream 1.
                            let starts_new_barrier = payload.len() > UDP_FEC_MAX_MSG_BYTES;
                            let queue_res = media_stream.queue_message(&payload);
                            let queue_full_backpressure = matches!(
                                &queue_res,
                                Err(core_proto::ProtoError::InvalidPayload(_))
                            );
                            if queue_res.is_ok() {
                                let seq = media_stream.last_queued_seq();
                                if starts_new_barrier {
                                    reliable_barrier = Some(ReliableBarrier {
                                        trigger_seq: seq,
                                        last_seq: seq,
                                        deadline: now + reliable_barrier_hold(&media_stream),
                                    });
                                } else if let Some(ref mut b) = reliable_barrier {
                                    b.last_seq = seq;
                                }
                            }
                            let room = MAX_PACED_RELIABLE_PKTS.saturating_sub(paced_reliable_tx.len());
                            for raw in media_stream.drain_send_packets(now, room) {
                                push_paced_reliable(&mut paced_reliable_tx, NOISE_INNER_REL_DATA, raw, now);
                            }
                            let est_backlog_ms = tx_bucket.estimated_backlog_ms(
                                paced_reliable_tx.len() + paced_dgram_tx.len(),
                            );
                            if let Some(tx) = done {
                                let reply = if queue_full_backpressure {
                                    Ok(1500)
                                } else {
                                    queue_res.map(|()| est_backlog_ms).map_err(TransportError::from)
                                };
                                let _ = tx.send(reply);
                            }
                            if flush_paced_tx(
                                &socket,
                                remote,
                                &mut cipher,
                                &mut tx_scratch,
                                &mut paced_reliable_tx,
                                &mut paced_dgram_tx,
                                &mut tx_bucket,
                                &mut next_pace_at,
                                &mut last_tx,
                                media_stall.as_ref(),
                                &mut consecutive_send_errs,
                            )
                            .await
                            {
                                break;
                            }
                        }
                        Some(NoiseCmd::ResetMediaStream { done }) => {
                            // Preserve Stream-1 sequence continuity across close_media()/open_media()
                            // so the peer never drops subsequent RelayRegisterPacket(Media) as duplicate.
                            media_stream.flush_unsent_tx_queue();
                            media_stream.clear_ready_msgs();
                            fec_rx = FecReassembler::new();
                            reliable_barrier = None;
                            paced_reliable_tx.clear();
                            paced_dgram_tx.clear();
                            next_pace_at = None;
                            let _ = done.send(());
                        }
                        Some(NoiseCmd::RecordPeerPacketLoss) => {
                            fec_selector.record_packet_loss(Instant::now());
                        }
                        Some(NoiseCmd::Keepalive) => {
                            let now = Instant::now();
                            let media_active = media_open_flag.load(Ordering::Acquire);
                            let body_bytes: [u8; 2];
                            let body: &[u8] = if media_active {
                                body_bytes = cipher.rx_loss_permille(now).to_be_bytes();
                                &body_bytes
                            } else {
                                &[]
                            };
                            if send_plaintext_now(
                                &socket,
                                remote,
                                &mut cipher,
                                &mut tx_scratch,
                                NOISE_INNER_KEEPALIVE,
                                body,
                                &mut last_tx,
                                &mut consecutive_send_errs,
                            )
                            .await
                            {
                                break;
                            }
                            if media_active {
                                last_telemetry_tx = now;
                            }
                        }
                        Some(NoiseCmd::Close) | None => {
                            closing = true;
                            let _ = send_plaintext_now(
                                &socket,
                                remote,
                                &mut cipher,
                                &mut tx_scratch,
                                NOISE_INNER_CLOSE,
                                &[],
                                &mut last_tx,
                                &mut consecutive_send_errs,
                            )
                            .await;
                            break;
                        }
                    }
                }
                recv_res = socket.recv_from(&mut rx_buf) => {
                    match recv_res {
                        Ok((n, src)) => {
                            let now = Instant::now();
                            let prev_highest = cipher.highest_rx_nonce();
                            let Ok((inner_type, body)) = cipher.decrypt_packet_in_place(&mut rx_buf[..n], now) else {
                                continue;
                            };
                            // Authenticate via local_sid + AEAD before allowing NAT roaming; require
                            // strictly newer nonce so delayed packets from an old path cannot revert `remote`.
                            if src != remote && cipher.highest_rx_nonce() > prev_highest {
                                remote = src;
                            }
                            last_rx = now;
                            match inner_type {
                                NOISE_INNER_REL_DATA => {
                                    if let Some(frame) = RelDataFrame::decode(body) {
                                        let sid = frame.stream_id;
                                        if sid == NOISE_STREAM_CONTROL_OR_DIR {
                                            if ctrl_stream.on_data(frame).is_ok() {
                                                drain_stream_to_channel(&mut ctrl_stream, &ctrl_in_tx);
                                            }
                                            // Backpressure: withhold ACK while consumer queue is full so
                                            // zero reliable Control frames are dropped and actor never stalls.
                                            if !ctrl_stream.has_ready_messages() {
                                                let loss_pm = cipher.rx_loss_permille(now);
                                                if let Some(ack) = ctrl_stream.take_ack_if_dirty(loss_pm) {
                                                    if send_plaintext_now(
                                                        &socket,
                                                        remote,
                                                        &mut cipher,
                                                        &mut tx_scratch,
                                                        NOISE_INNER_REL_ACK,
                                                        &ack.encode(),
                                                        &mut last_tx,
                                                        &mut consecutive_send_errs,
                                                    )
                                                    .await
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        } else if sid == NOISE_STREAM_RELIABLE_MEDIA {
                                            if media_stream.on_data(frame).is_ok() {
                                                if let Some(ref mtx) = media_in_tx {
                                                    drain_stream_to_channel(&mut media_stream, mtx);
                                                }
                                            }
                                            if !media_stream.has_ready_messages() {
                                                let loss_pm = cipher.rx_loss_permille(now);
                                                if let Some(ack) = media_stream.take_ack_if_dirty(loss_pm) {
                                                    if send_plaintext_now(
                                                        &socket,
                                                        remote,
                                                        &mut cipher,
                                                        &mut tx_scratch,
                                                        NOISE_INNER_REL_ACK,
                                                        &ack.encode(),
                                                        &mut last_tx,
                                                        &mut consecutive_send_errs,
                                                    )
                                                    .await
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                NOISE_INNER_REL_ACK => {
                                    if let Some(ack) = RelAckFrame::decode(body) {
                                        if ack.stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                            let mut out = ctrl_stream.on_ack(ack, now);
                                            out.extend(ctrl_stream.drain_send_packets(now, 64));
                                            let mut fatal = false;
                                            for raw in out {
                                                if send_plaintext_now(
                                                    &socket,
                                                    remote,
                                                    &mut cipher,
                                                    &mut tx_scratch,
                                                    NOISE_INNER_REL_DATA,
                                                    &raw,
                                                    &mut last_tx,
                                                    &mut consecutive_send_errs,
                                                )
                                                .await
                                                {
                                                    fatal = true;
                                                    break;
                                                }
                                            }
                                            if fatal {
                                                break;
                                            }
                                        } else if ack.stream_id == NOISE_STREAM_RELIABLE_MEDIA {
                                            let fast = media_stream.on_ack(ack, now);
                                            clear_barrier_if_done(
                                &mut reliable_barrier,
                                &media_stream,
                                paced_reliable_tx.is_empty(),
                                now,
                            );
                                            let room = MAX_PACED_RELIABLE_PKTS.saturating_sub(paced_reliable_tx.len());
                                            let mut more = fast;
                                            if room > more.len() {
                                                more.extend(media_stream.drain_send_packets(now, room - more.len()));
                                            }
                                            if !more.is_empty() {
                                                for raw in more {
                                                    push_paced_reliable(&mut paced_reliable_tx, NOISE_INNER_REL_DATA, raw, now);
                                                }
                                                if flush_paced_tx(
                                                    &socket,
                                                    remote,
                                                    &mut cipher,
                                                    &mut tx_scratch,
                                                    &mut paced_reliable_tx,
                                                    &mut paced_dgram_tx,
                                                    &mut tx_bucket,
                                                    &mut next_pace_at,
                                                    &mut last_tx,
                                                    media_stall.as_ref(),
                                                    &mut consecutive_send_errs,
                                                )
                                                .await
                                                {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                NOISE_INNER_MEDIA_DGRAM => {
                                    if let Some(ref mtx) = media_in_tx {
                                        if let Some(msg) = fec_rx.push_datagram(body, now) {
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
    media_open: Arc<AtomicBool>,
    dgram_disabled: Arc<AtomicBool>,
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
        let outcome = connect_noise_endpoint(
            &config.endpoint,
            if can_early { &reg_bytes } else { &[] },
            false,
            NOISE_HANDSHAKE_TIMEOUT,
        )
        .await?;
        let sent_early = outcome.used_early_payload;
        let early_resp = outcome.early_resp.clone();

        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(512);
        let (media_in_tx, media_in_rx) = mpsc::channel::<Vec<u8>>(256);
        let media_open = Arc::new(AtomicBool::new(false));
        let media_stall = Arc::new(StallTracker::new());
        let (shared, actor) = spawn_noise_session_actor(
            outcome,
            config.fec_mode,
            ctrl_in_tx,
            Some(media_in_tx),
            Arc::clone(&media_open),
            Some(Arc::clone(&media_stall)),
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
        let dgram_disabled = Arc::new(AtomicBool::new(
            reply.reason.contains(NOISE_NO_DGRAM_CAP_TAG),
        ));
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
            media_open,
            dgram_disabled,
            media_closed_tx,
            _media_closed_rx: media_closed_rx,
            media_init_lock: Mutex::new(()),
            ctrl_stall: Arc::new(StallTracker::new()),
            media_stall,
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
                if reply.reason.contains(NOISE_NO_DGRAM_CAP_TAG) {
                    self.dgram_disabled.store(true, Ordering::Release);
                }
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
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .shared
            .cmd_tx
            .send(NoiseCmd::ResetMediaStream { done: done_tx })
            .await
            .is_ok()
        {
            let _ = done_rx.await;
        }
        let mut mrx = self.media_rx.lock().await;
        while mrx.try_recv().is_ok() {}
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
        let backlog_ms = rx.await.map_err(|_| TransportError::Closed)??;
        let elapsed_ms = (started.elapsed().as_millis() as u64).max(backlog_ms);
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
        if self.dgram_disabled.load(Ordering::Acquire) {
            return self.send(Channel::Media, record).await;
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
        let backlog_ms = rx.await.map_err(|_| TransportError::Closed)??;
        let elapsed_ms = (started.elapsed().as_millis() as u64).max(backlog_ms);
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
                                if matches!(
                                    reply.status,
                                    RelayStatus::PeerPaired | RelayStatus::MediaBound
                                ) && reply.reason.contains(NOISE_NO_DGRAM_CAP_TAG)
                                {
                                    self.dgram_disabled.store(true, Ordering::Release);
                                }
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
        let outcome = connect_noise_endpoint(
            endpoint,
            if fits_early { &early } else { &[] },
            fits_early,
            timeout,
        )
        .await?;
        if outcome.used_early_payload && !outcome.early_resp.is_empty() {
            return String::from_utf8(outcome.early_resp)
                .map_err(|e| TransportError::InvalidConfig(format!("invalid dir utf8: {e}")));
        }
        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (shared, _actor) = spawn_noise_session_actor(
            outcome,
            core_proto::FecMode::Off,
            ctrl_in_tx,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
        );
        struct CloseOnDrop(NoiseSessionShared);
        impl Drop for CloseOnDrop {
            fn drop(&mut self) {
                let _ = self.0.cmd_tx.try_send(NoiseCmd::Close);
            }
        }
        let _guard = CloseOnDrop(shared.clone());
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
        let outcome = connect_noise_endpoint(
            endpoint,
            if fits_early { &early } else { &[] },
            false,
            timeout,
        )
        .await?;
        let sent_early = outcome.used_early_payload;
        let early_resp = outcome.early_resp.clone();
        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(128);
        let (shared, actor) = spawn_noise_session_actor(
            outcome,
            core_proto::FecMode::Off,
            ctrl_in_tx,
            None,
            Arc::new(AtomicBool::new(false)),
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
        rx.await.map_err(|_| TransportError::Closed)?.map(|_| ())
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

impl Drop for NoiseUdpDirectoryChannel {
    fn drop(&mut self) {
        let _ = self.shared.closed_tx.send(true);
        let _ = self.shared.cmd_tx.try_send(NoiseCmd::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_proto::{generate_noise_static_keypair, NoiseInitReplayCache, accept_0rtt};

    #[test]
    fn tx_token_bucket_and_bounded_queues_and_rto_barrier() {
        let t0 = Instant::now();
        let mut bucket = TxTokenBucket::new(NOISE_TX_PACE_PPS, NOISE_TX_BURST_CAP, t0);
        let mut drained = 0usize;
        while bucket.try_consume() {
            drained += 1;
        }
        assert_eq!(drained, NOISE_TX_BURST_CAP as usize);
        // Simulate a 15.6ms Windows default timer tick: ~93 tokens must refill (not 6).
        bucket.refill(t0 + Duration::from_micros(15_600));
        let mut tick_drained = 0usize;
        while bucket.try_consume() {
            tick_drained += 1;
        }
        assert!(tick_drained >= 90, "expected >=90 pkts on 15.6ms tick, got {tick_drained}");

        // Unreliable queue stays bounded at MAX_PACED_DGRAM_PKTS.
        let mut dq = VecDeque::new();
        for i in 0..(MAX_PACED_DGRAM_PKTS + 50) {
            push_paced_dgram(
                &mut dq,
                PacedPlaintextPkt {
                    inner_type: NOISE_INNER_MEDIA_DGRAM,
                    body: Bytes::from(vec![i as u8]),
                    enqueued_at: t0,
                },
            );
        }
        assert_eq!(dq.len(), MAX_PACED_DGRAM_PKTS);

        // Reliable queue stays strictly bounded (no OOM fallthrough).
        let mut rq = VecDeque::new();
        for _ in 0..(MAX_PACED_RELIABLE_PKTS + 50) {
            push_paced_reliable(&mut rq, NOISE_INNER_REL_DATA, vec![1], t0);
        }
        assert_eq!(rq.len(), MAX_PACED_RELIABLE_PKTS);

        let stream = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        assert!(reliable_barrier_hold(&stream) >= Duration::from_millis(400));
    }

    #[tokio::test]
    async fn actor_preserves_seq_on_reset_backpressures_ctrl_and_roams_safely() {
        let (srv_priv, srv_pub) = generate_noise_static_keypair();
        let psk = derive_psk_bytes("test-noise-actor-token");
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();

        let (pending, init_pkt) =
            initiate_0rtt(&srv_pub, &psk, 1001, unix_now_ms(), &[]).unwrap();
        let mut replay = NoiseInitReplayCache::new();
        let accepted = accept_0rtt(
            &srv_priv,
            &srv_pub,
            &psk,
            &mut replay,
            &init_pkt,
            unix_now_ms(),
            Instant::now(),
        )
        .unwrap();
        let resp_pkt = accepted.encode_init_resp(unix_now_ms(), &[]).unwrap();
        let (client_keys, _, _) = pending.complete_handshake(&resp_pkt).unwrap();
        let mut srv_cipher = NoiseDataCipher::new(accepted.into_session_keys());

        let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Vec<u8>>(1);
        let (media_in_tx, _media_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (shared, actor) = spawn_noise_session_actor(
            HandshakeOutcome {
                socket: client_sock,
                remote: server_addr,
                keys: client_keys,
                early_resp: Vec::new(),
                used_early_payload: false,
                rtt: Duration::from_millis(10),
            },
            core_proto::FecMode::Off,
            ctrl_in_tx,
            Some(media_in_tx),
            Arc::new(AtomicBool::new(true)),
            None,
        );

        // 1. Send Stream-1 msg, reset media stream, send another Stream-1 msg -> seq must NOT reset to 1.
        let (d1, r1) = oneshot::channel();
        shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_RELIABLE_MEDIA,
                data: b"msg-one".to_vec(),
                done: Some(d1),
            })
            .await
            .unwrap();
        r1.await.unwrap().unwrap();
        let mut buf = [0u8; 2048];
        let (n1, _) = tokio::time::timeout(Duration::from_secs(1), server_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (t1, b1) = srv_cipher.decrypt_packet(&buf[..n1], Instant::now()).unwrap();
        assert_eq!(t1, NOISE_INNER_REL_DATA);
        assert_eq!(RelDataFrame::decode(&b1).unwrap().seq, 1);

        let (rd, rr) = oneshot::channel();
        shared
            .cmd_tx
            .send(NoiseCmd::ResetMediaStream { done: rd })
            .await
            .unwrap();
        rr.await.unwrap();

        let (d2, r2) = oneshot::channel();
        shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_RELIABLE_MEDIA,
                data: b"msg-two".to_vec(),
                done: Some(d2),
            })
            .await
            .unwrap();
        r2.await.unwrap().unwrap();
        let (n2, _) = tokio::time::timeout(Duration::from_secs(1), server_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (_, b2) = srv_cipher.decrypt_packet(&buf[..n2], Instant::now()).unwrap();
        assert_eq!(RelDataFrame::decode(&b2).unwrap().seq, 2);

        // 2. Control backpressure: send 3 Control msgs while ctrl_in_rx (cap=1) is unread.
        //    Verify NO ACK arrives while full, and ALL 3 arrive intact once drained.
        let mut srv_ctrl = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
        for label in [b"ctrl-1".as_slice(), b"ctrl-2", b"ctrl-3"] {
            srv_ctrl.queue_message(label).unwrap();
        }
        for raw in srv_ctrl.drain_send_packets(Instant::now(), 8) {
            let pkt = srv_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
            server_sock.send_to(&pkt, client_addr).await.unwrap();
        }
        // ctrl-1 fills ctrl_in_rx (cap=1) so cum_ack=1 is allowed, while ctrl-2 and ctrl-3 stay
        // in ctrl_stream.ready_msgs and MUST NOT be ACKed until the consumer drains.
        let ack_deadline = tokio::time::Instant::now() + Duration::from_millis(80);
        while let Ok(Ok((na, _))) =
            tokio::time::timeout_at(ack_deadline, server_sock.recv_from(&mut buf)).await
        {
            if let Ok((NOISE_INNER_REL_ACK, ab)) =
                srv_cipher.decrypt_packet(&buf[..na], Instant::now())
            {
                if let Some(ack) = RelAckFrame::decode(&ab) {
                    if ack.stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                        assert!(
                            ack.cum_ack <= 1 && ack.sack_bits == 0,
                            "must withhold ACK for backpressured ctrl-2/ctrl-3, got {ack:?}"
                        );
                    }
                }
            }
        }
        let mut got = Vec::new();
        for _ in 0..3 {
            let m = tokio::time::timeout(Duration::from_secs(1), ctrl_in_rx.recv())
                .await
                .unwrap()
                .unwrap();
            got.push(m);
        }
        assert_eq!(got, vec![b"ctrl-1".to_vec(), b"ctrl-2".to_vec(), b"ctrl-3".to_vec()]);

        // 3. Authenticated NAT roaming from a new ephemeral port succeeds (spoofed packet ignored).
        let alt_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        alt_sock.send_to(&[0x12u8; 40], client_addr).await.unwrap();
        let roam_pkt = srv_cipher.encrypt_packet(NOISE_INNER_KEEPALIVE, &[]).unwrap();
        alt_sock.send_to(&roam_pkt, client_addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        shared.cmd_tx.send(NoiseCmd::Keepalive).await.unwrap();
        let (nk, _) = tokio::time::timeout(Duration::from_secs(1), alt_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(nk > 0, "reply must roam to authenticated alt_addr");

        shared.cmd_tx.send(NoiseCmd::Close).await.unwrap();
        let _ = actor.await;
    }

    #[tokio::test]
    async fn reliable_barrier_clears_under_30fps_pframes_and_100ms_rtt_acks() {
        let (srv_priv, srv_pub) = generate_noise_static_keypair();
        let psk = derive_psk_bytes("test-barrier-release-token");
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();

        let (pending, init_pkt) =
            initiate_0rtt(&srv_pub, &psk, 2002, unix_now_ms(), &[]).unwrap();
        let mut replay = NoiseInitReplayCache::new();
        let accepted = accept_0rtt(
            &srv_priv,
            &srv_pub,
            &psk,
            &mut replay,
            &init_pkt,
            unix_now_ms(),
            Instant::now(),
        )
        .unwrap();
        let resp_pkt = accepted.encode_init_resp(unix_now_ms(), &[]).unwrap();
        let (client_keys, _, _) = pending.complete_handshake(&resp_pkt).unwrap();
        let mut srv_cipher = NoiseDataCipher::new(accepted.into_session_keys());

        let (ctrl_in_tx, _ctrl_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (media_in_tx, _media_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (shared, actor) = spawn_noise_session_actor(
            HandshakeOutcome {
                socket: client_sock,
                remote: server_addr,
                keys: client_keys,
                early_resp: Vec::new(),
                used_early_payload: false,
                rtt: Duration::from_millis(10),
            },
            core_proto::FecMode::Off,
            ctrl_in_tx,
            Some(media_in_tx),
            Arc::new(AtomicBool::new(true)),
            None,
        );

        // Arm barrier with initial VideoConfig on Stream 1.
        let (done_tx, done_rx) = oneshot::channel();
        shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_RELIABLE_MEDIA,
                data: b"video-config".to_vec(),
                done: Some(done_tx),
            })
            .await
            .unwrap();
        done_rx.await.unwrap().unwrap();

        // Simulate 100ms RTT delayed ACKs while sending continuous 30fps small P-frames (~660ms).
        let mut srv_media = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        let mut pending_acks: VecDeque<(tokio::time::Instant, RelAckFrame)> = VecDeque::new();
        let mut saw_dgram = false;
        let mut buf = [0u8; 2048];
        let mut frame_tick = tokio::time::interval(Duration::from_millis(33));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(750);

        while tokio::time::Instant::now() < deadline && !saw_dgram {
            let next_ack_at = pending_acks.front().map(|(at, _)| *at);
            tokio::select! {
                _ = frame_tick.tick() => {
                    let _ = shared.cmd_tx.send(NoiseCmd::SendMediaDgram {
                        payload: Bytes::from(vec![0x5Au8; 600]),
                        high_redundancy: false,
                        done: None,
                    }).await;
                }
                _ = async {
                    if let Some(at) = next_ack_at {
                        tokio::time::sleep_until(at).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if next_ack_at.is_some() => {
                    if let Some((_, ack)) = pending_acks.pop_front() {
                        let pkt = srv_cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()).unwrap();
                        let _ = server_sock.send_to(&pkt, client_addr).await;
                    }
                }
                recv = server_sock.recv_from(&mut buf) => {
                    if let Ok((n, _)) = recv {
                        if let Ok((inner, body)) = srv_cipher.decrypt_packet(&buf[..n], Instant::now()) {
                            if inner == NOISE_INNER_MEDIA_DGRAM {
                                saw_dgram = true;
                            } else if inner == NOISE_INNER_REL_DATA {
                                if let Some(frame) = RelDataFrame::decode(&body) {
                                    let _ = srv_media.on_data(frame);
                                    if let Some(ack) = srv_media.take_ack_if_dirty(0) {
                                        pending_acks.push_back((tokio::time::Instant::now() + Duration::from_millis(100), ack));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        assert!(saw_dgram, "reliable_barrier must clear and return continuous 30fps P-frames to NOISE_INNER_MEDIA_DGRAM");
        shared.cmd_tx.send(NoiseCmd::Close).await.unwrap();
        let _ = actor.await;
    }

    #[test]
    fn handshake_retry_delays_adapts_to_rtt() {
        assert_eq!(
            handshake_retry_delays(None),
            [
                Duration::from_millis(900),
                Duration::from_millis(1800),
                Duration::from_millis(2700),
            ]
        );
        assert_eq!(
            handshake_retry_delays(Some(Duration::from_millis(20))),
            [
                Duration::from_millis(500),
                Duration::from_millis(1000),
                Duration::from_millis(1500),
            ]
        );
        assert_eq!(
            handshake_retry_delays(Some(Duration::from_millis(800))),
            [
                Duration::from_millis(2000),
                Duration::from_millis(4000),
                Duration::from_millis(6000),
            ]
        );
        assert_eq!(
            handshake_retry_delays(Some(Duration::from_millis(2000))),
            [
                Duration::from_millis(2500),
                Duration::from_millis(4500),
                Duration::from_millis(6500),
            ]
        );
    }

    #[tokio::test]
    async fn high_rtt_retry_omits_early_payload_when_disallowed() {
        let (srv_priv, srv_pub) = generate_noise_static_keypair();
        let psk = derive_psk_bytes("test-no-duplicate-early-token");
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let mut replay = NoiseInitReplayCache::new();
            let mut buf = [0u8; 2048];

            let (n0, cli0) =
                tokio::time::timeout(Duration::from_secs(2), server_sock.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let acc0 = accept_0rtt(
                &srv_priv,
                &srv_pub,
                &psk,
                &mut replay,
                &buf[..n0],
                unix_now_ms(),
                Instant::now(),
            )
            .unwrap();
            let early0 = acc0.early_payload.to_vec();
            assert!(!early0.is_empty(), "attempt #0 must carry early_payload");
            let resp0 = acc0.encode_init_resp(unix_now_ms(), b"ok-0rtt").unwrap();

            // Retry #1 fires at 500ms while Attempt #0 response is delayed to 650ms.
            let (n1, _) =
                tokio::time::timeout(Duration::from_secs(2), server_sock.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let acc1 = accept_0rtt(
                &srv_priv,
                &srv_pub,
                &psk,
                &mut replay,
                &buf[..n1],
                unix_now_ms(),
                Instant::now(),
            )
            .unwrap();
            assert!(
                acc1.early_payload.is_empty(),
                "retry #1 must omit early_payload when allow_early_on_retry is false"
            );

            tokio::time::sleep(Duration::from_millis(150)).await;
            server_sock.send_to(&resp0, cli0).await.unwrap();
        });

        let out = handshake_single_addr(
            server_addr,
            srv_pub,
            psk,
            b"RP-reg-payload".to_vec(),
            false,
            Some(Duration::from_millis(20)),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        srv_task.await.unwrap();
        assert!(out.used_early_payload);
        assert_eq!(out.early_resp, b"ok-0rtt");
    }

    #[tokio::test]
    async fn dropped_initial_0rtt_recovers_with_empty_retry() {
        let (srv_priv, srv_pub) = generate_noise_static_keypair();
        let psk = derive_psk_bytes("test-dropped-0rtt-token");
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let mut replay = NoiseInitReplayCache::new();
            let mut buf = [0u8; 2048];

            // Drop Attempt #0 completely.
            let (n0, _) =
                tokio::time::timeout(Duration::from_secs(2), server_sock.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let acc0 = accept_0rtt(
                &srv_priv,
                &srv_pub,
                &psk,
                &mut replay,
                &buf[..n0],
                unix_now_ms(),
                Instant::now(),
            )
            .unwrap();
            assert!(!acc0.early_payload.is_empty(), "attempt #0 must carry early_payload");

            // Accept Retry #1 which must have empty early_payload.
            let (n1, cli1) =
                tokio::time::timeout(Duration::from_secs(2), server_sock.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let acc1 = accept_0rtt(
                &srv_priv,
                &srv_pub,
                &psk,
                &mut replay,
                &buf[..n1],
                unix_now_ms(),
                Instant::now(),
            )
            .unwrap();
            assert!(
                acc1.early_payload.is_empty(),
                "retry #1 must omit early_payload when allow_early_on_retry is false"
            );
            let resp1 = acc1.encode_init_resp(unix_now_ms(), &[]).unwrap();
            server_sock.send_to(&resp1, cli1).await.unwrap();
        });

        let out = handshake_single_addr(
            server_addr,
            srv_pub,
            psk,
            b"RP-reg-payload".to_vec(),
            false,
            Some(Duration::from_millis(20)),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        srv_task.await.unwrap();
        assert!(!out.used_early_payload);
        assert!(out.early_resp.is_empty());
    }

    #[tokio::test]
    async fn stream1_queue_full_returns_nonfatal_backpressure_and_tick_not_starved() {
        let (srv_priv, srv_pub) = generate_noise_static_keypair();
        let psk = derive_psk_bytes("test-stream1-bp-token");
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let (pending, init_pkt) =
            initiate_0rtt(&srv_pub, &psk, 2002, unix_now_ms(), &[]).unwrap();
        let mut replay = NoiseInitReplayCache::new();
        let accepted = accept_0rtt(
            &srv_priv,
            &srv_pub,
            &psk,
            &mut replay,
            &init_pkt,
            unix_now_ms(),
            Instant::now(),
        )
        .unwrap();
        let resp_pkt = accepted.encode_init_resp(unix_now_ms(), &[]).unwrap();
        let (client_keys, _, _) = pending.complete_handshake(&resp_pkt).unwrap();
        let mut srv_cipher = NoiseDataCipher::new(accepted.into_session_keys());

        let (ctrl_in_tx, _ctrl_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (media_in_tx, _media_in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (shared, actor) = spawn_noise_session_actor(
            HandshakeOutcome {
                socket: client_sock,
                remote: server_addr,
                keys: client_keys,
                early_resp: Vec::new(),
                used_early_payload: false,
                rtt: Duration::from_millis(50),
            },
            core_proto::FecMode::Off,
            ctrl_in_tx,
            Some(media_in_tx),
            Arc::new(AtomicBool::new(true)),
            None,
        );

        // 1. Overflow Stream-1 tx queue (> 2048 chunks) via SendReliable and verify non-fatal Ok(1500).
        let big = vec![0xABu8; 256 * 1024];
        let mut saw_stall = false;
        for _ in 0..16 {
            let (tx, rx) = oneshot::channel();
            shared
                .cmd_tx
                .send(NoiseCmd::SendReliable {
                    stream_id: NOISE_STREAM_RELIABLE_MEDIA,
                    data: big.clone(),
                    done: Some(tx),
                })
                .await
                .unwrap();
            let ms = rx.await.unwrap().expect("queue-full must NOT fail fatally");
            if ms == 1500 {
                saw_stall = true;
                break;
            }
        }
        assert!(saw_stall, "expected non-fatal 1500ms backpressure stall");
        assert!(!*shared.closed_rx.borrow(), "actor must stay alive after Stream-1 queue full");

        // 2. Send a Control message on Stream 0 without ACKing, while flooding media dgrams;
        //    tick.tick() must NOT be starved and must retransmit Stream 0!
        let (ctx, crx) = oneshot::channel();
        shared
            .cmd_tx
            .send(NoiseCmd::SendReliable {
                stream_id: NOISE_STREAM_CONTROL_OR_DIR,
                data: b"must-retransmit".to_vec(),
                done: Some(ctx),
            })
            .await
            .unwrap();
        crx.await.unwrap().unwrap();

        let flood_tx = shared.cmd_tx.clone();
        let flood_task = tokio::spawn(async move {
            let d = Bytes::from_static(&[1u8; 100]);
            for _ in 0..120 {
                let _ = flood_tx.try_send(NoiseCmd::SendMediaDgram {
                    payload: d.clone(),
                    high_redundancy: false,
                    done: None,
                });
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let mut buf = [0u8; 2048];
        let mut ctrl_rx_count = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while ctrl_rx_count < 2 && tokio::time::Instant::now() < deadline {
            if let Ok(Ok((n, _))) =
                tokio::time::timeout(Duration::from_millis(200), server_sock.recv_from(&mut buf))
                    .await
            {
                if let Ok((NOISE_INNER_REL_DATA, body)) =
                    srv_cipher.decrypt_packet(&buf[..n], Instant::now())
                {
                    if let Some(frame) = RelDataFrame::decode(&body) {
                        if frame.stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                            ctrl_rx_count += 1;
                        }
                    }
                }
            }
        }
        flood_task.abort();
        assert!(
            ctrl_rx_count >= 2,
            "expected Stream-0 retransmit under media flood, got {ctrl_rx_count}"
        );

        let _ = shared.cmd_tx.send(NoiseCmd::Close).await;
        let _ = actor.await;
    }
}
