//! Single-port zero-certificate `Noise-IKpsk2` true 0-RTT pure-UDP relay server.
//!
//! Multiplexes on one UDP port (IPv4 + companion `[::]` IPv6):
//! - `[0x00, b'R', b'P', b'S']` (12B): GeoIP-gated rate-limited private STUN reflection
//! - `0x10` (`PKT_INIT_0RTT`): constant-time `mac1` gate BEFORE DH, ±30s timestamp, shared IPv4+IPv6
//!   65s anti-replay, 0-byte silent drop on any unauthorized/malformed/replayed packet
//! - `0x12` (`PKT_DATA`): per-session encrypted frames with monotonic-nonce NAT roaming

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    accept_0rtt, derive_psk_bytes, NoiseDataCipher, NoiseInitReplayCache, NoiseSessionKeys,
    RelAckFrame, RelDataFrame, RelayRegisterPacket, RelayReply, RelayStatus,
    ReliableStreamEndpoint, MAX_ROOM_ID_LEN, NOISE_DIR_EARLY_PREFIX, NOISE_INNER_CLOSE,
    NOISE_INNER_KEEPALIVE, NOISE_INNER_MEDIA_DGRAM, NOISE_INNER_REL_ACK, NOISE_INNER_REL_DATA,
    NOISE_STREAM_CONTROL_OR_DIR, NOISE_STREAM_RELIABLE_MEDIA, NOISE_UDP_PKT_DATA,
    NOISE_UDP_PKT_INIT_0RTT,
};
use serde::Deserialize;
use serde_json::json;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::geo::GeoPolicyMode;
use crate::hub::{
    pack_loss_pm, preview_tier_to_str, sanitize_host_platform, sanitize_screen_state,
    unpack_fresh_loss_pm, AuthFailLimiter, DirectoryBroadcastEvent, HostPreviewSnapshot,
    NoisePeerLink, OnlineHostInfo, PeerRegistrationGuard, RelayHub, RelayOutbound,
    DEFAULT_MAX_AUTH_FAILURES_PER_IP, MAX_PREVIEW_B64_LEN, MAX_PREVIEW_BYTES,
};
use crate::quic::STUN_REQ_MAGIC;

const STUN_RESP_MAGIC: [u8; 4] = [0x01, b'R', b'P', b'S'];
const STUN_REQ_LEN: usize = 12;
const STUN_BUCKET_BURST: f64 = 64.0;
const STUN_BUCKET_PER_SEC: f64 = 128.0;
const NOISE_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(70);
const NOISE_PRE_REG_TIMEOUT: Duration = Duration::from_secs(5);
const NOISE_ACTOR_TICK: Duration = Duration::from_millis(15);
const PREVIEW_WATCH_INTERVAL_MS: u64 = 1_500;
const MAX_DIRECTORY_NAME_CHARS: usize = 64;
const MAX_DIR_PREAUTH_BYTES: usize = 8 * 1024;
const MAX_NOISE_SESSIONS: usize = 2048;
const MAX_RELAY_RELIABLE_PKTS: usize = 512;
const MAX_RELAY_DGRAM_PKTS: usize = 256;
const RELAY_TX_BURST_PKTS: f64 = 16.0;
const RELAY_TX_PKTS_PER_MS: f64 = 8.0;

struct TokenBucket {
    tokens: f64,
    burst: f64,
    per_ms: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(burst: f64, per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            burst,
            per_ms: per_sec / 1000.0,
            last_refill: now,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        let elapsed_ms = now.saturating_duration_since(self.last_refill).as_secs_f64() * 1000.0;
        if elapsed_ms > 0.0 {
            self.tokens = (self.tokens + elapsed_ms * self.per_ms).min(self.burst);
            self.last_refill = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Priority-separated strictly bounded TX pacer (`reliable_tx` always drains before `dgram_tx`)
/// paced by an elapsed-time token bucket.
pub(crate) struct RelayTxPacer {
    reliable_tx: VecDeque<Vec<u8>>,
    dgram_tx: VecDeque<Vec<u8>>,
    reliable_cap: usize,
    dgram_cap: usize,
    tokens: f64,
    burst: f64,
    per_ms: f64,
    last_refill: Instant,
    next_pace_at: Option<tokio::time::Instant>,
}

impl RelayTxPacer {
    pub(crate) fn new(now: Instant) -> Self {
        Self::with_caps(MAX_RELAY_RELIABLE_PKTS, MAX_RELAY_DGRAM_PKTS, now)
    }

    pub(crate) fn with_caps(reliable_cap: usize, dgram_cap: usize, now: Instant) -> Self {
        Self {
            reliable_tx: VecDeque::new(),
            dgram_tx: VecDeque::new(),
            reliable_cap: reliable_cap.max(1),
            dgram_cap: dgram_cap.max(1),
            tokens: RELAY_TX_BURST_PKTS,
            burst: RELAY_TX_BURST_PKTS,
            per_ms: RELAY_TX_PKTS_PER_MS,
            last_refill: now,
            next_pace_at: None,
        }
    }

    /// Returns `false` when the bounded reliable queue is saturated (caller must disconnect
    /// cleanly instead of growing unboundedly or silently dropping reliable records).
    pub(crate) fn push_reliable(&mut self, pkt: Vec<u8>) -> bool {
        if self.reliable_tx.len() >= self.reliable_cap {
            return false;
        }
        self.reliable_tx.push_back(pkt);
        true
    }

    /// O(1) drop-oldest push into the strictly bounded unreliable media datagram queue.
    pub(crate) fn push_dgram(&mut self, pkt: Vec<u8>) {
        if self.dgram_tx.len() >= self.dgram_cap {
            let _ = self.dgram_tx.pop_front();
        }
        self.dgram_tx.push_back(pkt);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.reliable_tx.is_empty() && self.dgram_tx.is_empty()
    }

    pub(crate) fn next_deadline(&self) -> Option<tokio::time::Instant> {
        self.next_pace_at
    }

    fn refill(&mut self, now: Instant) {
        let elapsed_ms = now.saturating_duration_since(self.last_refill).as_secs_f64() * 1000.0;
        if elapsed_ms > 0.0 {
            self.tokens = (self.tokens + elapsed_ms * self.per_ms).min(self.burst);
            self.last_refill = now;
        }
    }

    /// Pops the next packet to transmit if tokens allow, always prioritizing `reliable_tx` over `dgram_tx`.
    pub(crate) fn pop_next(&mut self, now: Instant) -> Option<(bool, Vec<u8>)> {
        self.refill(now);
        if self.tokens < 1.0 {
            self.update_deadline(now);
            return None;
        }
        let next = if let Some(pkt) = self.reliable_tx.pop_front() {
            Some((true, pkt))
        } else {
            self.dgram_tx.pop_front().map(|pkt| (false, pkt))
        };
        if next.is_some() {
            self.tokens -= 1.0;
        }
        self.update_deadline(now);
        next
    }

    fn requeue_reliable_front(&mut self, pkt: Vec<u8>, now: Instant) {
        self.reliable_tx.push_front(pkt);
        self.tokens = (self.tokens + 1.0).min(self.burst);
        self.next_pace_at = Some(tokio::time::Instant::from_std(now) + Duration::from_millis(1));
    }

    fn update_deadline(&mut self, now: Instant) {
        if self.is_empty() {
            self.next_pace_at = None;
        } else if self.tokens >= 1.0 {
            self.next_pace_at = Some(tokio::time::Instant::from_std(now));
        } else {
            let deficit = (1.0 - self.tokens).max(0.0);
            let wait_ms = (deficit / self.per_ms).ceil().max(1.0) as u64;
            self.next_pace_at =
                Some(tokio::time::Instant::from_std(now) + Duration::from_millis(wait_ms));
        }
    }

    pub(crate) fn flush(&mut self, socket: &UdpSocket, peer: SocketAddr, now: Instant) {
        while let Some((is_reliable, pkt)) = self.pop_next(now) {
            match socket.try_send_to(&pkt, peer) {
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if is_reliable {
                        self.requeue_reliable_front(pkt, now);
                    } else {
                        self.next_pace_at =
                            Some(tokio::time::Instant::from_std(now) + Duration::from_millis(1));
                    }
                    return;
                }
                Err(_) => {}
            }
        }
        self.update_deadline(now);
    }

    pub(crate) fn flush_if_due(&mut self, socket: &UdpSocket, peer: SocketAddr, now: Instant) {
        if self.is_empty() {
            self.next_pace_at = None;
            return;
        }
        let due = match self.next_pace_at {
            None => true,
            Some(dl) => tokio::time::Instant::from_std(now) >= dl,
        };
        if due {
            self.flush(socket, peer, now);
        }
    }
}

/// Shared state across companion IPv4 and IPv6 Noise-UDP listeners preventing cross-family
/// 0-RTT replay, enforcing global session caps atomically before DH, and isolating spoofable
/// pre-`mac1` UDP drops from TCP/QUIC auth rate-limit tables.
pub struct NoiseSharedState {
    replay_cache: StdMutex<NoiseInitReplayCache>,
    active_sessions: AtomicUsize,
    init_fail_limiter: StdMutex<AuthFailLimiter>,
    max_sessions: usize,
}

impl Default for NoiseSharedState {
    fn default() -> Self {
        Self::new(MAX_NOISE_SESSIONS, DEFAULT_MAX_AUTH_FAILURES_PER_IP)
    }
}

impl NoiseSharedState {
    pub fn new(max_sessions: usize, max_init_failures_per_ip: usize) -> Self {
        Self {
            replay_cache: StdMutex::new(NoiseInitReplayCache::new()),
            active_sessions: AtomicUsize::new(0),
            init_fail_limiter: StdMutex::new(AuthFailLimiter::new(max_init_failures_per_ip)),
            max_sessions: max_sessions.max(1),
        }
    }

    fn is_init_rate_limited(&self, ip: IpAddr, now: Instant) -> bool {
        self.init_fail_limiter.lock().unwrap().is_limited(ip, now)
    }

    fn record_init_failure(&self, ip: IpAddr, now: Instant) {
        self.init_fail_limiter
            .lock()
            .unwrap()
            .record_failure(ip, now);
    }

    fn try_reserve_session(&self) -> bool {
        self.active_sessions
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur < self.max_sessions {
                    Some(cur + 1)
                } else {
                    None
                }
            })
            .is_ok()
    }

    fn release_session(&self) {
        self.active_sessions.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SessionSlotGuard {
    shared: Arc<NoiseSharedState>,
    reap_tx: mpsc::Sender<u32>,
    server_sid: u32,
}

impl Drop for SessionSlotGuard {
    fn drop(&mut self) {
        self.shared.release_session();
        let _ = self.reap_tx.try_send(self.server_sid);
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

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

fn tune_server_udp_buffers(sock: &std::net::UdpSocket) {
    let sock_ref = socket2::SockRef::from(sock);
    for size in [16 * 1024 * 1024, 8 * 1024 * 1024, 4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024] {
        if sock_ref.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [16 * 1024 * 1024, 8 * 1024 * 1024, 4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024] {
        if sock_ref.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
}

pub fn bind_noise_udp_socket(listen_addr: SocketAddr) -> Result<Arc<UdpSocket>> {
    let std_sock = std::net::UdpSocket::bind(listen_addr)
        .with_context(|| format!("failed to bind noise_udp listen {listen_addr}"))?;
    std_sock.set_nonblocking(true)?;
    tune_server_udp_buffers(&std_sock);
    Ok(Arc::new(UdpSocket::from_std(std_sock)?))
}

pub fn bind_companion_ipv6_noise_udp_socket(port: u16) -> Option<Arc<UdpSocket>> {
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    sock.set_only_v6(true).ok()?;
    sock.set_nonblocking(true).ok()?;
    sock.bind(&v6_addr.into()).ok()?;
    let std_sock: std::net::UdpSocket = sock.into();
    tune_server_udp_buffers(&std_sock);
    UdpSocket::from_std(std_sock).ok().map(Arc::new)
}

#[derive(Debug, Deserialize)]
struct DirectoryRequest {
    #[serde(default)]
    relay_token: String,
    action: String,
    #[serde(default)]
    room_id: String,
    #[serde(default)]
    host_name: String,
    #[serde(default)]
    host_id_pub_hex: String,
    #[serde(default)]
    width: u16,
    #[serde(default)]
    height: u16,
    #[serde(default)]
    fps: u8,
    #[serde(default)]
    in_session: bool,
    #[serde(default)]
    active_client_name: Option<String>,
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    screen_state: Option<String>,
    #[serde(default)]
    captured_at_ms: u64,
    #[serde(default)]
    preview_b64: Option<String>,
    #[serde(default)]
    preview_quality: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    platform: Option<String>,
}

fn sanitize_opt_client_name(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(MAX_DIRECTORY_NAME_CHARS).collect())
        }
    })
}

fn geo_status_json(st: &crate::geo::GeoPolicyStatus) -> serde_json::Value {
    json!({
        "ok": true,
        "configured": st.configured,
        "effective": st.effective,
        "vps_region": st.vps_region,
        "blocked_count": st.blocked_count,
        "cn_v4_ranges": st.cn_v4_ranges,
        "cn_v6_ranges": st.cn_v6_ranges,
    })
}

fn token_matches_noise_psk(hub: &RelayHub, provided: &str) -> bool {
    if provided.trim().is_empty() {
        return true; // Caller already passed constant-time Noise PSK mac1 gate!
    }
    let current = hub.current_token();
    if hub.token_matches(provided) {
        return true;
    }
    // Also accept hex-encoded derived PSK sent by rp-key://v1/ clients.
    let expected_psk_hex = hex::encode(derive_psk_bytes(&current));
    use subtle::ConstantTimeEq;
    let p = provided.trim().as_bytes();
    let e = expected_psk_hex.as_bytes();
    p.len() == e.len() && bool::from(p.ct_eq(e))
}

struct NoiseDgramGuard {
    hub: Arc<RelayHub>,
    conn_id: u64,
}
impl Drop for NoiseDgramGuard {
    fn drop(&mut self) {
        self.hub.unregister_noise_dgram_conn(self.conn_id);
    }
}

struct DirectoryAnnounceGuard {
    hub: Arc<RelayHub>,
    room_id: String,
    dir_id: u64,
}
impl Drop for DirectoryAnnounceGuard {
    fn drop(&mut self) {
        self.hub.remove_announced_host(&self.room_id, self.dir_id);
    }
}

struct DirectoryWatcherGuard {
    hub: Arc<RelayHub>,
    watcher_id: u64,
}
impl Drop for DirectoryWatcherGuard {
    fn drop(&mut self) {
        self.hub.unregister_preview_watcher_by_id(self.watcher_id);
    }
}

fn send_noise_close(socket: &UdpSocket, peer: SocketAddr, cipher: &mut NoiseDataCipher) {
    // Emit two NOISE_INNER_CLOSE packets back-to-back to reduce idle-timeout hang on single drop.
    for _ in 0..2 {
        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_CLOSE, &[]) {
            let _ = socket.try_send_to(&pkt, peer);
        }
    }
}

fn stream_has_pending_work(s: &ReliableStreamEndpoint) -> bool {
    s.inflight_count() > 0 || s.queued_chunks() > 0
}

fn maybe_update_peer_on_nonce(
    raw_pkt: &[u8],
    src_addr: SocketAddr,
    highest_rx_nonce: &mut Option<u64>,
    peer: &mut SocketAddr,
) {
    if raw_pkt.len() >= 13 {
        let pkt_nonce = u64::from_be_bytes(raw_pkt[5..13].try_into().unwrap());
        if highest_rx_nonce.is_none_or(|h| pkt_nonce > h) {
            *highest_rx_nonce = Some(pkt_nonce);
            *peer = src_addr;
        }
    }
}

fn update_retransmit_deadline(
    deadline: &mut Option<tokio::time::Instant>,
    needs_tick: bool,
    now: Instant,
) {
    if needs_tick {
        if deadline.is_none() {
            *deadline = Some(tokio::time::Instant::from_std(now) + NOISE_ACTOR_TICK);
        }
    } else {
        *deadline = None;
    }
}

/// Runs the single-port `Noise-IKpsk2` UDP server listener loop.
pub async fn run_noise_udp_listener(
    socket: Arc<UdpSocket>,
    server_priv: [u8; 32],
    server_pub: [u8; 32],
    hub: Arc<RelayHub>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    run_noise_udp_listener_with_shared(
        socket,
        server_priv,
        server_pub,
        hub,
        Arc::new(NoiseSharedState::default()),
        shutdown,
    )
    .await
}

/// Runs the single-port `Noise-IKpsk2` UDP server listener loop sharing replay cache,
/// session capacity, and pre-`mac1` rate limiter across IPv4 and IPv6 listeners.
pub async fn run_noise_udp_listener_with_shared(
    socket: Arc<UdpSocket>,
    server_priv: [u8; 32],
    server_pub: [u8; 32],
    hub: Arc<RelayHub>,
    shared: Arc<NoiseSharedState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    // Owned exclusively inside the recv task: zero global mutex on PKT_DATA hot path.
    let mut sessions: HashMap<u32, mpsc::Sender<(SocketAddr, Vec<u8>)>> = HashMap::new();
    let (reap_tx, mut reap_rx) = mpsc::channel::<u32>(MAX_NOISE_SESSIONS);
    let mut token_ver_rx = hub.subscribe_token_version();
    let mut active_psk = derive_psk_bytes(&hub.current_token());
    let mut stun_bucket = TokenBucket::new(STUN_BUCKET_BURST, STUN_BUCKET_PER_SEC, Instant::now());
    let mut rx_buf = vec![0u8; 2048];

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
                    active_psk = derive_psk_bytes(&hub.current_token());
                }
            }
            Some(dead_sid) = reap_rx.recv() => {
                sessions.remove(&dead_sid);
            }
            recv_res = socket.recv_from(&mut rx_buf) => {
                let (n, peer) = match recv_res {
                    Ok(v) => v,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            ErrorKind::ConnectionReset
                                | ErrorKind::WouldBlock
                                | ErrorKind::Interrupted
                        ) {
                            continue;
                        }
                        warn!(error = %err, "noise_udp recv error");
                        continue;
                    }
                };
                if n == 0 {
                    continue;
                }
                let pkt = &rx_buf[..n];
                let peer_ip = peer.ip();

                // 1. GeoIP silent drop BEFORE STUN, mac1, or session dispatch.
                if !hub.geo_guard().is_allowed(peer_ip) {
                    debug!(%peer, "silently dropping UDP packet blocked by GeoIP policy");
                    continue;
                }

                // 2. Private self-hosted STUN reflection on the exact same UDP port (rate-limited, non-blocking).
                if n == STUN_REQ_LEN && pkt[0..4] == STUN_REQ_MAGIC {
                    if stun_bucket.take(Instant::now()) {
                        let reply = encode_stun_reply(&pkt[4..12], peer);
                        let _ = socket.try_send_to(&reply, peer);
                    }
                    continue;
                }

                // 3. `PKT_DATA` (`0x12`) lock-free dispatch by `server_sid`.
                if pkt[0] == NOISE_UDP_PKT_DATA && n >= 13 {
                    let sid = u32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    if let Some(tx) = sessions.get(&sid) {
                        let _ = tx.try_send((peer, pkt.to_vec()));
                    }
                    continue;
                }

                // 4. `PKT_INIT_0RTT` (`0x10`) — rate-limited & slot-reserved BEFORE DH!
                if pkt[0] == NOISE_UDP_PKT_INIT_0RTT {
                    let now_inst = Instant::now();
                    if shared.is_init_rate_limited(peer_ip, now_inst) {
                        continue;
                    }
                    if sessions.len() >= MAX_NOISE_SESSIONS {
                        sessions.retain(|_, tx| !tx.is_closed());
                    }
                    if !shared.try_reserve_session() {
                        continue;
                    }
                    let accepted_opt = {
                        let mut replay_cache = shared.replay_cache.lock().unwrap();
                        accept_0rtt(
                            &server_priv,
                            &server_pub,
                            &active_psk,
                            &mut replay_cache,
                            pkt,
                            unix_now_ms(),
                            now_inst,
                        )
                    };
                    let Some(accepted) = accepted_opt else {
                        shared.release_session();
                        shared.record_init_failure(peer_ip, now_inst);
                        continue;
                    };
                    let server_sid = accepted.server_sid;
                    if sessions.contains_key(&server_sid) {
                        shared.release_session();
                        continue;
                    }
                    let early = accepted.early_payload.clone();
                    let chan_cap = if early.starts_with(NOISE_DIR_EARLY_PREFIX) {
                        128
                    } else {
                        2048
                    };
                    let (pkt_tx, pkt_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(chan_cap);
                    sessions.insert(server_sid, pkt_tx);
                    let slot_guard = SessionSlotGuard {
                        shared: Arc::clone(&shared),
                        reap_tx: reap_tx.clone(),
                        server_sid,
                    };

                    let sock = Arc::clone(&socket);
                    let hub_c = Arc::clone(&hub);
                    tokio::spawn(async move {
                        let _slot = slot_guard;
                        handle_accepted_session(sock, peer, peer_ip, accepted, early, pkt_rx, hub_c)
                            .await;
                    });
                }
            }
        }
    }
    Ok(())
}

async fn execute_oneshot_dir_action(
    req: DirectoryRequest,
    hub: &Arc<RelayHub>,
) -> serde_json::Value {
    match req.action.as_str() {
        "list_hosts" => {
            json!({ "ok": true, "hosts": hub.list_online_hosts() })
        }
        "get_geo_policy" => geo_status_json(&hub.geo_policy_status()),
        "set_geo_policy" => {
            let parsed_mode = req
                .policy
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing policy field"))
                .and_then(|raw| raw.parse::<GeoPolicyMode>());
            match parsed_mode {
                Ok(mode) => {
                    let hub_geo = Arc::clone(hub);
                    match tokio::task::spawn_blocking(move || hub_geo.set_geo_policy(mode)).await {
                        Ok(Ok(st)) => geo_status_json(&st),
                        Ok(Err(err)) => {
                            json!({ "ok": false, "error": format!("failed to persist geo_policy: {err}") })
                        }
                        Err(e) => json!({ "ok": false, "error": format!("geo task failed: {e}") }),
                    }
                }
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            }
        }
        other => json!({ "ok": false, "error": format!("unsupported action '{other}'") }),
    }
}

async fn handle_accepted_session(
    socket: Arc<UdpSocket>,
    mut peer: SocketAddr,
    peer_ip: IpAddr,
    accepted: core_proto::NoiseServerAccepted,
    early_payload: Vec<u8>,
    mut pkt_rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    hub: Arc<RelayHub>,
) {
    // Subscribe BEFORE auth/registration so concurrent kick_all() can never be missed.
    let mut kick_epoch_rx = hub.subscribe_kick_epoch();
    let initial_kick_epoch = *kick_epoch_rx.borrow();

    let Some(conn_permit) = hub.try_acquire_connection(peer_ip) else {
        return;
    };
    let _permit = conn_permit;

    // Fast 0-RTT path for single-shot directory RPC (`list_hosts`, `get_geo_policy`, `set_geo_policy`).
    if let Some(json_bytes) = early_payload.strip_prefix(NOISE_DIR_EARLY_PREFIX) {
        if json_bytes.len() <= MAX_DIR_PREAUTH_BYTES {
            if let Ok(text) = std::str::from_utf8(json_bytes) {
                if let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) {
                    if !token_matches_noise_psk(&hub, &req.relay_token) {
                        hub.record_rejected_auth_for_ip(peer_ip);
                        let resp_json =
                            json!({ "ok": false, "error": "invalid relay_token" }).to_string();
                        if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), resp_json.as_bytes())
                        {
                            let _ = socket.send_to(&pkt, peer).await;
                        }
                        return;
                    }
                    if matches!(
                        req.action.as_str(),
                        "list_hosts" | "get_geo_policy" | "set_geo_policy"
                    ) {
                        let resp_json = execute_oneshot_dir_action(req, &hub).await.to_string();
                        if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), resp_json.as_bytes())
                        {
                            let _ = socket.send_to(&pkt, peer).await;
                        }
                        return;
                    }
                    // Persistent directory stream (`watch_directory` or `announce_host`) with 0-RTT reply!
                    let (init_resp_json, mode) = begin_persistent_dir_stream(req, &hub);
                    let Ok(resp_pkt) =
                        accepted.encode_init_resp(unix_now_ms(), init_resp_json.as_bytes())
                    else {
                        return;
                    };
                    let _ = socket.send_to(&resp_pkt, peer).await;
                    let mut cipher = NoiseDataCipher::new(accepted.into_session_keys());
                    if let Some(m) = mode {
                        run_persistent_dir_loop(
                            socket,
                            &mut peer,
                            &mut cipher,
                            pkt_rx,
                            hub,
                            m,
                            kick_epoch_rx,
                            initial_kick_epoch,
                        )
                        .await;
                    }
                    return;
                }
            }
        }
    }

    // Fast 0-RTT path for `"RP"` Control registration inside `0x10`!
    let mut initial_ctrl_peer = None;
    let mut early_resp_bytes = Vec::new();
    let (dgram_out_tx, mut dgram_out_rx) = mpsc::channel::<Bytes>(1024);
    let mut ctrl_conn_id: Option<u64> = None;
    let mut peer_link_rx: Option<watch::Receiver<Option<NoisePeerLink>>> = None;
    let mut local_rx_loss: Option<Arc<AtomicU64>> = None;
    let mut _lazy_dgram_guard: Option<NoiseDgramGuard> = None;

    if early_payload.len() >= 7 && &early_payload[..2] == b"RP" {
        if let Ok(pkt) = RelayRegisterPacket::decode(&early_payload) {
            if pkt.channel == core_proto::Channel::Control {
                if !token_matches_noise_psk(&hub, &pkt.payload.relay_token) {
                    hub.record_rejected_auth_for_ip(peer_ip);
                    let rej = RelayReply {
                        status: RelayStatus::AuthRejected,
                        reason: "invalid relay_token".into(),
                    };
                    if let Ok(enc) = rej.encode() {
                        if let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &enc) {
                            let _ = socket.send_to(&resp_pkt, peer).await;
                        }
                    }
                    return;
                }
                let (conn_id, pl_rx, loss_atom) =
                    hub.register_noise_dgram_conn(dgram_out_tx.clone());
                ctrl_conn_id = Some(conn_id);
                peer_link_rx = Some(pl_rx);
                local_rx_loss = Some(loss_atom);
                _lazy_dgram_guard = Some(NoiseDgramGuard {
                    hub: Arc::clone(&hub),
                    conn_id,
                });
                let reg = hub.register_noise_udp(&pkt, Some(conn_id));
                if let Ok(enc) = reg.initial_reply.encode() {
                    early_resp_bytes = enc;
                }
                if reg.accepted {
                    initial_ctrl_peer = Some(reg);
                } else {
                    if let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &early_resp_bytes)
                    {
                        let _ = socket.send_to(&resp_pkt, peer).await;
                    }
                    return;
                }
            }
        }
    }

    let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &early_resp_bytes) else {
        return;
    };
    let _ = socket.send_to(&resp_pkt, peer).await;

    let keys: NoiseSessionKeys = accepted.into_session_keys();
    let mut cipher = NoiseDataCipher::new(keys);
    let mut stream0 = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
    let mut stream1 = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);

    let mut ctrl_rx: Option<mpsc::Receiver<RelayOutbound>> = None;
    let mut ctrl_target: Option<Arc<StdMutex<crate::hub::RouteTarget>>> = None;
    let mut _ctrl_guard: Option<PeerRegistrationGuard> = None;

    if let Some(reg) = initial_ctrl_peer {
        _ctrl_guard = Some(PeerRegistrationGuard::new(Arc::clone(&hub), reg.peer_id));
        ctrl_rx = Some(reg.rx);
        ctrl_target = Some(reg.target_slot);
    }

    let mut media_rx: Option<mpsc::Receiver<RelayOutbound>> = None;
    let mut media_target: Option<Arc<StdMutex<crate::hub::RouteTarget>>> = None;
    let mut _media_guard: Option<PeerRegistrationGuard> = None;

    let mut peer_link: Option<NoisePeerLink> = peer_link_rx
        .as_ref()
        .and_then(|rx| rx.borrow().clone());
    let mut last_rx = Instant::now();
    let mut highest_rx_nonce: Option<u64> = None;
    let reg_deadline = tokio::time::Instant::from_std(last_rx) + NOISE_PRE_REG_TIMEOUT;
    let mut retransmit_deadline: Option<tokio::time::Instant> = None;
    let mut pacer = RelayTxPacer::new(last_rx);
    let mut send_close_on_exit = false;

    'actor: loop {
        let now_loop = Instant::now();
        let needs_tick = stream_has_pending_work(&stream0) || stream_has_pending_work(&stream1);
        update_retransmit_deadline(&mut retransmit_deadline, needs_tick, now_loop);
        let idle_deadline = tokio::time::Instant::from_std(last_rx) + NOISE_SESSION_IDLE_TIMEOUT;
        let is_registered = ctrl_rx.is_some();
        let pace_deadline = pacer.next_deadline();

        tokio::select! {
            biased;
            res = kick_epoch_rx.changed() => {
                if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                    send_close_on_exit = true;
                    break 'actor;
                }
            }
            ch = async {
                match peer_link_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            }, if peer_link_rx.is_some() => {
                if ch.is_err() {
                    peer_link_rx = None;
                    peer_link = None;
                } else if let Some(ref rx) = peer_link_rx {
                    peer_link = rx.borrow().clone();
                }
            }
            _ = async {
                if let Some(dl) = pace_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if pace_deadline.is_some() => {
                pacer.flush(&socket, peer, Instant::now());
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                send_close_on_exit = true;
                break 'actor;
            }
            _ = tokio::time::sleep_until(reg_deadline), if !is_registered => {
                break 'actor;
            }
            out_opt = async {
                match ctrl_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match out_opt {
                    Some(RelayOutbound::InitialReply(r)) | Some(RelayOutbound::NoticeReply(r)) => {
                        if let Ok(enc) = r.encode() {
                            if stream0.queue_message(&enc).is_err() {
                                warn!("closing Noise-UDP control session: stream0 queue full");
                                send_close_on_exit = true;
                                break 'actor;
                            }
                            flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                        }
                    }
                    Some(RelayOutbound::Data(bytes)) => {
                        if stream0.queue_message(&bytes).is_err() {
                            warn!("closing Noise-UDP control session: stream0 queue full");
                            send_close_on_exit = true;
                            break 'actor;
                        }
                        flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                    }
                    Some(RelayOutbound::Close(opt_r)) => {
                        if let Some(r) = opt_r {
                            if let Ok(enc) = r.encode() {
                                if stream0.queue_message(&enc).is_ok() {
                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 16).await;
                                }
                            }
                        }
                        send_close_on_exit = true;
                        break 'actor;
                    }
                    None => {
                        send_close_on_exit = true;
                        break 'actor;
                    }
                }
            }
            mout_opt = async {
                match media_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match mout_opt {
                    Some(RelayOutbound::InitialReply(r)) | Some(RelayOutbound::NoticeReply(r)) => {
                        if let Ok(enc) = r.encode() {
                            if stream1.queue_message(&enc).is_err() {
                                warn!("closing Noise-UDP session: stream1 queue full");
                                send_close_on_exit = true;
                                break 'actor;
                            }
                            let now = Instant::now();
                            for raw in stream1.drain_send_packets(now, 48) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                    if !pacer.push_reliable(pkt) {
                                        warn!("closing Noise-UDP session: reliable TX pacer full");
                                        send_close_on_exit = true;
                                        break 'actor;
                                    }
                                }
                            }
                            pacer.flush_if_due(&socket, peer, now);
                        }
                    }
                    Some(RelayOutbound::Data(bytes)) => {
                        if stream1.queue_message(&bytes).is_err() {
                            warn!("closing Noise-UDP session: stream1 queue full");
                            send_close_on_exit = true;
                            break 'actor;
                        }
                        let now = Instant::now();
                        for raw in stream1.drain_send_packets(now, 48) {
                            if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                if !pacer.push_reliable(pkt) {
                                    warn!("closing Noise-UDP session: reliable TX pacer full");
                                    send_close_on_exit = true;
                                    break 'actor;
                                }
                            }
                        }
                        pacer.flush_if_due(&socket, peer, now);
                    }
                    Some(RelayOutbound::Close(_)) | None => {
                        media_rx = None;
                        media_target = None;
                        _media_guard = None;
                    }
                }
            }
            dgram_opt = dgram_out_rx.recv() => {
                if let Some(dgram) = dgram_opt {
                    let now = Instant::now();
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_MEDIA_DGRAM, &dgram) {
                        pacer.push_dgram(pkt);
                    }
                    pacer.flush_if_due(&socket, peer, now);
                }
            }
            in_opt = pkt_rx.recv() => {
                let Some((src_addr, raw_pkt)) = in_opt else {
                    break 'actor;
                };
                let now = Instant::now();
                let Ok((inner_type, body)) = cipher.decrypt_packet(&raw_pkt, now) else {
                    continue;
                };
                // Monotonic-nonce NAT roaming: delayed packets from an old address never revert `peer`.
                maybe_update_peer_on_nonce(&raw_pkt, src_addr, &mut highest_rx_nonce, &mut peer);
                last_rx = now;
                match inner_type {
                    NOISE_INNER_REL_DATA => {
                        let Some(frame) = RelDataFrame::decode(&body) else { continue };
                        let sid = frame.stream_id;
                        if sid == NOISE_STREAM_CONTROL_OR_DIR {
                            if stream0.on_data(frame).is_ok() {
                                while let Some(msg) = stream0.pop_message() {
                                    if let Some(target) = ctrl_target.as_ref() {
                                        let payload = Bytes::from(msg);
                                        if payload.len() >= 2 && payload[0..2] == core_proto::RELAY_REPLY_MAGIC {
                                            hub.record_rejected_auth_for_ip(peer_ip);
                                            warn!("disconnecting peer attempting to forward forged RelayReply over Noise-UDP");
                                            send_close_on_exit = true;
                                            break 'actor;
                                        }
                                        if let Some(peer_tx) = hub.take_forward_target(target, &payload) {
                                            let len = payload.len();
                                            match peer_tx.try_send(RelayOutbound::Data(payload)) {
                                                Ok(()) => hub.record_bytes_relayed(len),
                                                Err(_) => {
                                                    warn!("disconnecting peer on saturated Control channel instead of ACK-and-drop");
                                                    send_close_on_exit = true;
                                                    break 'actor;
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    // Deferred registration after empty Dual-Stack probe.
                                    if let Some(json_bytes) = msg.strip_prefix(NOISE_DIR_EARLY_PREFIX) {
                                        if json_bytes.len() > MAX_DIR_PREAUTH_BYTES {
                                            let err = json!({ "ok": false, "error": "directory payload too large" }).to_string();
                                            let _ = stream0.queue_message(err.as_bytes());
                                            flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 16).await;
                                            break 'actor;
                                        }
                                        if let Ok(text) = std::str::from_utf8(json_bytes) {
                                            if let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) {
                                                if !token_matches_noise_psk(&hub, &req.relay_token) {
                                                    hub.record_rejected_auth_for_ip(peer_ip);
                                                    let err = json!({ "ok": false, "error": "invalid relay_token" }).to_string();
                                                    let _ = stream0.queue_message(err.as_bytes());
                                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                                                    send_close_on_exit = true;
                                                    break 'actor;
                                                }
                                                if matches!(req.action.as_str(), "list_hosts" | "get_geo_policy" | "set_geo_policy") {
                                                    let resp = execute_oneshot_dir_action(req, &hub).await.to_string();
                                                    let _ = stream0.queue_message(resp.as_bytes());
                                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                                                } else {
                                                    let (init_resp, mode) = begin_persistent_dir_stream(req, &hub);
                                                    let _ = stream0.queue_message(init_resp.as_bytes());
                                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 16).await;
                                                    if let Some(m) = mode {
                                                        run_persistent_dir_loop_with_stream(
                                                            socket,
                                                            &mut peer,
                                                            &mut cipher,
                                                            &mut stream0,
                                                            pkt_rx,
                                                            hub,
                                                            m,
                                                            kick_epoch_rx,
                                                            initial_kick_epoch,
                                                            highest_rx_nonce,
                                                        )
                                                        .await;
                                                        return;
                                                    }
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    if let Ok(reg_pkt) = RelayRegisterPacket::decode(&msg) {
                                        if reg_pkt.channel == core_proto::Channel::Control {
                                            if !token_matches_noise_psk(&hub, &reg_pkt.payload.relay_token) {
                                                hub.record_rejected_auth_for_ip(peer_ip);
                                                let rej = RelayReply {
                                                    status: RelayStatus::AuthRejected,
                                                    reason: "invalid relay_token".into(),
                                                };
                                                if let Ok(enc) = rej.encode() {
                                                    let _ = stream0.queue_message(&enc);
                                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                                                }
                                                send_close_on_exit = true;
                                                break 'actor;
                                            }
                                            let (cid, pl_rx, loss_atom) =
                                                hub.register_noise_dgram_conn(dgram_out_tx.clone());
                                            ctrl_conn_id = Some(cid);
                                            peer_link = pl_rx.borrow().clone();
                                            peer_link_rx = Some(pl_rx);
                                            local_rx_loss = Some(loss_atom);
                                            _lazy_dgram_guard = Some(NoiseDgramGuard {
                                                hub: Arc::clone(&hub),
                                                conn_id: cid,
                                            });
                                            let reg = hub.register_noise_udp(&reg_pkt, Some(cid));
                                            if let Ok(enc) = reg.initial_reply.encode() {
                                                let _ = stream0.queue_message(&enc);
                                                flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                                            }
                                            if reg.accepted {
                                                _ctrl_guard = Some(PeerRegistrationGuard::new(
                                                    Arc::clone(&hub),
                                                    reg.peer_id,
                                                ));
                                                ctrl_rx = Some(reg.rx);
                                                ctrl_target = Some(reg.target_slot);
                                            } else {
                                                send_close_on_exit = true;
                                                break 'actor;
                                            }
                                        }
                                    }
                                }
                            }
                            let loss_pm = cipher.rx_loss_permille(now);
                            if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                                    let _ = socket.try_send_to(&pkt, peer);
                                }
                            }
                        } else if sid == NOISE_STREAM_RELIABLE_MEDIA {
                            if stream1.on_data(frame).is_ok() {
                                while let Some(msg) = stream1.pop_message() {
                                    if let Some(target) = media_target.as_ref() {
                                        let payload = Bytes::from(msg);
                                        if payload.len() >= 2 && payload[0..2] == core_proto::RELAY_REPLY_MAGIC {
                                            hub.record_rejected_auth_for_ip(peer_ip);
                                            warn!("disconnecting peer attempting to forward forged RelayReply over Noise-UDP media");
                                            send_close_on_exit = true;
                                            break 'actor;
                                        }
                                        if let Some(peer_tx) = hub.take_forward_target(target, &payload) {
                                            let len = payload.len();
                                            match peer_tx.try_send(RelayOutbound::Data(payload)) {
                                                Ok(()) => hub.record_bytes_relayed(len),
                                                Err(_) => {
                                                    warn!("closing Noise-UDP session on saturated peer media channel instead of leaving half-dead session");
                                                    send_close_on_exit = true;
                                                    break 'actor;
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    if let Ok(reg_pkt) = RelayRegisterPacket::decode(&msg) {
                                        if reg_pkt.channel == core_proto::Channel::Media {
                                            if !token_matches_noise_psk(&hub, &reg_pkt.payload.relay_token) {
                                                hub.record_rejected_auth_for_ip(peer_ip);
                                                let rej = RelayReply {
                                                    status: RelayStatus::AuthRejected,
                                                    reason: "invalid relay_token".into(),
                                                };
                                                if let Ok(enc) = rej.encode() {
                                                    let _ = stream1.queue_message(&enc);
                                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream1, 48).await;
                                                }
                                                continue;
                                            }
                                            let reg = hub.register_noise_udp(&reg_pkt, ctrl_conn_id);
                                            if let Ok(enc) = reg.initial_reply.encode() {
                                                let _ = stream1.queue_message(&enc);
                                                flush_reliable_stream(&socket, peer, &mut cipher, &mut stream1, 48).await;
                                            }
                                            if reg.accepted {
                                                _media_guard = Some(PeerRegistrationGuard::new(
                                                    Arc::clone(&hub),
                                                    reg.peer_id,
                                                ));
                                                media_rx = Some(reg.rx);
                                                media_target = Some(reg.target_slot);
                                            }
                                        }
                                    }
                                }
                            }
                            let loss_pm = cipher.rx_loss_permille(now);
                            if let Some(ack) = stream1.take_ack_if_dirty(loss_pm) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                                    let _ = socket.try_send_to(&pkt, peer);
                                }
                            }
                        }
                    }
                    NOISE_INNER_REL_ACK => {
                        if let Some(ack) = RelAckFrame::decode(&body) {
                            if ack.stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                for raw in stream0.on_ack(ack, now) {
                                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                        let _ = socket.try_send_to(&pkt, peer);
                                    }
                                }
                            } else if ack.stream_id == NOISE_STREAM_RELIABLE_MEDIA {
                                let fast = stream1.on_ack(ack, now);
                                if !fast.is_empty() {
                                    for raw in fast {
                                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                            if !pacer.push_reliable(pkt) {
                                                warn!("closing Noise-UDP session: reliable TX pacer full on fast retransmit");
                                                send_close_on_exit = true;
                                                break 'actor;
                                            }
                                        }
                                    }
                                    pacer.flush_if_due(&socket, peer, now);
                                }
                            }
                        }
                    }
                    NOISE_INNER_MEDIA_DGRAM => {
                        // Lock-free zero-copy unreliable datagram media forward between paired sessions.
                        if let Some(ref link) = peer_link {
                            let len = body.len();
                            if link.tx.try_send(Bytes::from(body)).is_ok() {
                                hub.record_bytes_relayed(len);
                            }
                        }
                    }
                    NOISE_INNER_KEEPALIVE => {
                        let reply_body = if body.len() >= 2 {
                            let peer_loss = u16::from_be_bytes([body[0], body[1]]);
                            let now_ms = unix_now_ms();
                            if let Some(ref atom) = local_rx_loss {
                                atom.store(pack_loss_pm(peer_loss, now_ms), Ordering::Release);
                            }
                            let combined = if let Some(ref link) = peer_link {
                                cipher
                                    .rx_loss_permille(now)
                                    .max(unpack_fresh_loss_pm(link.rx_loss.load(Ordering::Acquire), now_ms))
                            } else {
                                // Unpaired: never echo sender's own reported loss back to itself.
                                cipher.rx_loss_permille(now)
                            };
                            combined.to_be_bytes().to_vec()
                        } else {
                            Vec::new()
                        };
                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_KEEPALIVE, &reply_body) {
                            let _ = socket.try_send_to(&pkt, peer);
                        }
                    }
                    NOISE_INNER_CLOSE => {
                        break 'actor;
                    }
                    _ => {}
                }
            }
            _ = async {
                if let Some(dl) = retransmit_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if retransmit_deadline.is_some() => {
                retransmit_deadline = None;
                let now = Instant::now();
                let mut c_out = stream0.drain_send_packets(now, 32);
                c_out.extend(stream0.collect_retransmits(now, 32));
                for raw in c_out {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                        let _ = socket.try_send_to(&pkt, peer);
                    }
                }
                let mut m_out = stream1.drain_send_packets(now, 48);
                m_out.extend(stream1.collect_retransmits(now, 48));
                if !m_out.is_empty() {
                    for raw in m_out {
                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                            if !pacer.push_reliable(pkt) {
                                warn!("closing Noise-UDP session: reliable TX pacer full on retransmit");
                                send_close_on_exit = true;
                                break 'actor;
                            }
                        }
                    }
                    pacer.flush_if_due(&socket, peer, now);
                }
                let loss_pm = cipher.rx_loss_permille(now);
                if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                        let _ = socket.try_send_to(&pkt, peer);
                    }
                }
                if let Some(ack) = stream1.take_ack_if_dirty(loss_pm) {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                        let _ = socket.try_send_to(&pkt, peer);
                    }
                }
            }
        }
    }

    if send_close_on_exit {
        send_noise_close(&socket, peer, &mut cipher);
    }
}

enum PersistentDirMode {
    Watch {
        watcher_id: u64,
        _guard: DirectoryWatcherGuard,
    },
    Announce {
        dir_id: u64,
        room_id: String,
        current: Box<OnlineHostInfo>,
        _guard: DirectoryAnnounceGuard,
    },
}

fn begin_persistent_dir_stream(
    req: DirectoryRequest,
    hub: &Arc<RelayHub>,
) -> (String, Option<PersistentDirMode>) {
    match req.action.as_str() {
        "watch_directory" => {
            let watcher_id = hub.register_preview_watcher_with_quality(
                req.preview_quality.as_deref().unwrap_or("hd"),
            );
            let guard = DirectoryWatcherGuard {
                hub: Arc::clone(hub),
                watcher_id,
            };
            let hosts = hub.list_online_hosts();
            let resp = json!({ "ok": true, "event": "hosts", "hosts": hosts }).to_string();
            (
                resp,
                Some(PersistentDirMode::Watch {
                    watcher_id,
                    _guard: guard,
                }),
            )
        }
        "announce_host" => {
            let room_id = req.room_id.trim().to_string();
            let pub_hex = req.host_id_pub_hex.trim();
            let valid_pub_hex =
                pub_hex.len() == 64 && pub_hex.bytes().all(|b| b.is_ascii_hexdigit());
            if room_id.is_empty() || room_id.len() > MAX_ROOM_ID_LEN || !valid_pub_hex {
                return (
                    json!({ "ok": false, "error": "invalid announce_host fields" }).to_string(),
                    None,
                );
            }
            let dir_id = hub.next_directory_id();
            let current = OnlineHostInfo {
                room_id: room_id.clone(),
                host_name: if req.host_name.trim().is_empty() {
                    room_id.chars().take(MAX_DIRECTORY_NAME_CHARS).collect()
                } else {
                    req.host_name
                        .trim()
                        .chars()
                        .take(MAX_DIRECTORY_NAME_CHARS)
                        .collect()
                },
                host_id_pub_hex: pub_hex.to_string(),
                width: req.width,
                height: req.height,
                fps: req.fps,
                in_session: req.in_session,
                active_client_name: sanitize_opt_client_name(req.active_client_name),
                online_since_ms: unix_now_ms(),
                locked: req.locked,
                screen_state: sanitize_screen_state(
                    req.screen_state.as_deref().unwrap_or("unknown"),
                ),
                platform: sanitize_host_platform(req.platform.as_deref()),
            };
            if !hub.announce_host(dir_id, current.clone()) {
                return (
                    json!({ "ok": false, "error": "directory online host capacity reached" })
                        .to_string(),
                    None,
                );
            }
            let guard = DirectoryAnnounceGuard {
                hub: Arc::clone(hub),
                room_id: room_id.clone(),
                dir_id,
            };
            let (watch_active, watch_tier) = *hub.subscribe_preview_watch_state().borrow();
            let max_bytes = if watch_tier >= 2 {
                MAX_PREVIEW_BYTES
            } else {
                64 * 1024
            };
            let resp = json!({
                "ok": true,
                "preview_watch": watch_active,
                "max_preview_bytes": max_bytes,
                "preview_quality": preview_tier_to_str(watch_tier),
            })
            .to_string();
            (
                resp,
                Some(PersistentDirMode::Announce {
                    dir_id,
                    room_id,
                    current: Box::new(current),
                    _guard: guard,
                }),
            )
        }
        other => (
            json!({ "ok": false, "error": format!("unsupported action '{other}'") }).to_string(),
            None,
        ),
    }
}

async fn flush_reliable_stream(
    socket: &UdpSocket,
    peer: SocketAddr,
    cipher: &mut NoiseDataCipher,
    stream: &mut ReliableStreamEndpoint,
    max_pkts: usize,
) {
    let now = Instant::now();
    for raw in stream.drain_send_packets(now, max_pkts) {
        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
            let _ = socket.send_to(&pkt, peer).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_persistent_dir_loop(
    socket: Arc<UdpSocket>,
    peer: &mut SocketAddr,
    cipher: &mut NoiseDataCipher,
    pkt_rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    hub: Arc<RelayHub>,
    mode: PersistentDirMode,
    kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
) {
    let mut stream0 = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
    run_persistent_dir_loop_with_stream(
        socket,
        peer,
        cipher,
        &mut stream0,
        pkt_rx,
        hub,
        mode,
        kick_epoch_rx,
        initial_kick_epoch,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_persistent_dir_loop_with_stream(
    socket: Arc<UdpSocket>,
    peer: &mut SocketAddr,
    cipher: &mut NoiseDataCipher,
    stream0: &mut ReliableStreamEndpoint,
    mut pkt_rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    hub: Arc<RelayHub>,
    mut mode: PersistentDirMode,
    mut kick_epoch_rx: watch::Receiver<u64>,
    initial_kick_epoch: u64,
    mut highest_rx_nonce: Option<u64>,
) {
    let mut dir_events_rx = hub.subscribe_directory_events();
    let mut watch_state_rx = hub.subscribe_preview_watch_state();
    let mut last_rx = Instant::now();
    let mut retransmit_deadline: Option<tokio::time::Instant> = None;
    let mut send_close_on_exit = false;

    // Send cached previews immediately to new watchers.
    if matches!(mode, PersistentDirMode::Watch { .. }) {
        for snap in hub.list_host_previews() {
            let msg = json!({ "ok": true, "event": "preview", "preview": snap.as_ref() }).to_string();
            let _ = stream0.queue_message(msg.as_bytes());
        }
        flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
    }

    'dir: loop {
        let now_loop = Instant::now();
        update_retransmit_deadline(
            &mut retransmit_deadline,
            stream_has_pending_work(stream0),
            now_loop,
        );
        let idle_deadline = tokio::time::Instant::from_std(last_rx) + NOISE_SESSION_IDLE_TIMEOUT;

        tokio::select! {
            biased;
            res = kick_epoch_rx.changed() => {
                if res.is_err() || *kick_epoch_rx.borrow() != initial_kick_epoch {
                    send_close_on_exit = true;
                    break 'dir;
                }
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                send_close_on_exit = true;
                break 'dir;
            }
            ev = dir_events_rx.recv(), if matches!(mode, PersistentDirMode::Watch { .. }) => {
                match ev {
                    Ok(DirectoryBroadcastEvent::HostsUpdated) => {
                        let msg = json!({ "ok": true, "event": "hosts", "hosts": hub.list_online_hosts() }).to_string();
                        let _ = stream0.queue_message(msg.as_bytes());
                        flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                    }
                    Ok(DirectoryBroadcastEvent::PreviewUpdated(snap)) => {
                        let msg = json!({ "ok": true, "event": "preview", "preview": snap.as_ref() }).to_string();
                        let _ = stream0.queue_message(msg.as_bytes());
                        flush_reliable_stream(&socket, *peer, cipher, stream0, 48).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let msg = json!({ "ok": true, "event": "hosts", "hosts": hub.list_online_hosts() }).to_string();
                        let _ = stream0.queue_message(msg.as_bytes());
                        for snap in hub.list_host_previews() {
                            let pmsg = json!({ "ok": true, "event": "preview", "preview": snap.as_ref() }).to_string();
                            let _ = stream0.queue_message(pmsg.as_bytes());
                        }
                        flush_reliable_stream(&socket, *peer, cipher, stream0, 48).await;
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
                let _ = stream0.queue_message(msg.as_bytes());
                flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
            }
            in_opt = pkt_rx.recv() => {
                let Some((src_addr, raw_pkt)) = in_opt else { break 'dir; };
                let now = Instant::now();
                let Ok((inner_type, body)) = cipher.decrypt_packet(&raw_pkt, now) else { continue; };
                maybe_update_peer_on_nonce(&raw_pkt, src_addr, &mut highest_rx_nonce, peer);
                last_rx = now;
                match inner_type {
                    NOISE_INNER_REL_DATA => {
                        if let Some(frame) = RelDataFrame::decode(&body) {
                            if frame.stream_id == NOISE_STREAM_CONTROL_OR_DIR && stream0.on_data(frame).is_ok() {
                                while let Some(msg) = stream0.pop_message() {
                                    let json_bytes = msg.strip_prefix(NOISE_DIR_EARLY_PREFIX).unwrap_or(&msg);
                                    let Ok(text) = std::str::from_utf8(json_bytes) else { continue; };
                                    let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) else { continue; };
                                    if !token_matches_noise_psk(&hub, &req.relay_token) {
                                        send_close_on_exit = true;
                                        break 'dir;
                                    }
                                    match &mut mode {
                                        PersistentDirMode::Announce { dir_id, room_id, current, .. } => {
                                            match req.action.as_str() {
                                                "announce_host" => {
                                                    if !req.host_name.trim().is_empty() {
                                                        current.host_name = req.host_name.trim().chars().take(MAX_DIRECTORY_NAME_CHARS).collect();
                                                    }
                                                    if req.width > 0 { current.width = req.width; }
                                                    if req.height > 0 { current.height = req.height; }
                                                    if req.fps > 0 { current.fps = req.fps; }
                                                    current.in_session = req.in_session;
                                                    current.active_client_name = sanitize_opt_client_name(req.active_client_name);
                                                    current.locked = req.locked;
                                                    if let Some(ref ss) = req.screen_state {
                                                        current.screen_state = sanitize_screen_state(ss);
                                                    }
                                                    if req.platform.is_some() {
                                                        current.platform = sanitize_host_platform(req.platform.as_deref());
                                                    }
                                                    let _ = hub.announce_host(*dir_id, current.as_ref().clone());
                                                    let ack = json!({ "ok": true }).to_string();
                                                    let _ = stream0.queue_message(ack.as_bytes());
                                                    flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                                                }
                                                "preview_frame" => {
                                                    if req
                                                        .preview_b64
                                                        .as_ref()
                                                        .is_some_and(|b| b.len() > MAX_PREVIEW_B64_LEN)
                                                    {
                                                        let err = json!({ "ok": false, "error": "preview payload too large" }).to_string();
                                                        let _ = stream0.queue_message(err.as_bytes());
                                                        flush_reliable_stream(&socket, *peer, cipher, stream0, 16).await;
                                                        continue;
                                                    }
                                                    let screen_state = sanitize_screen_state(
                                                        req.screen_state.as_deref().unwrap_or("unknown"),
                                                    );
                                                    let snap = HostPreviewSnapshot {
                                                        room_id: room_id.clone(),
                                                        host_id_pub_hex: current.host_id_pub_hex.clone(),
                                                        screen_state: screen_state.clone(),
                                                        locked: req.locked,
                                                        width: req.width,
                                                        height: req.height,
                                                        captured_at_ms: if req.captured_at_ms == 0 {
                                                            unix_now_ms()
                                                        } else {
                                                            req.captured_at_ms
                                                        },
                                                        preview_b64: req
                                                            .preview_b64
                                                            .filter(|s| !s.is_empty())
                                                            .map(Arc::from),
                                                    };
                                                    current.locked = req.locked;
                                                    current.screen_state = screen_state;
                                                    let _ = hub.update_host_preview(*dir_id, snap);
                                                    let ack = json!({ "ok": true }).to_string();
                                                    let _ = stream0.queue_message(ack.as_bytes());
                                                    flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                                                }
                                                "keepalive" => {
                                                    let ack = json!({ "ok": true }).to_string();
                                                    let _ = stream0.queue_message(ack.as_bytes());
                                                    flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                                                }
                                                _ => {}
                                            }
                                        }
                                        PersistentDirMode::Watch { watcher_id, .. } => {
                                            match req.action.as_str() {
                                                "ping" => {
                                                    let ack = json!({ "ok": true, "event": "pong" }).to_string();
                                                    let _ = stream0.queue_message(ack.as_bytes());
                                                    flush_reliable_stream(&socket, *peer, cipher, stream0, 16).await;
                                                }
                                                "set_preview_quality" => {
                                                    hub.update_preview_watcher_quality(
                                                        *watcher_id,
                                                        req.preview_quality.as_deref().unwrap_or("hd"),
                                                    );
                                                    let ack = json!({ "ok": true }).to_string();
                                                    let _ = stream0.queue_message(ack.as_bytes());
                                                    flush_reliable_stream(&socket, *peer, cipher, stream0, 16).await;
                                                }
                                                "keepalive" => {
                                                    let ack = json!({ "ok": true }).to_string();
                                                    let _ = stream0.queue_message(ack.as_bytes());
                                                    flush_reliable_stream(&socket, *peer, cipher, stream0, 16).await;
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                            }
                            let loss_pm = cipher.rx_loss_permille(now);
                            if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                                    let _ = socket.try_send_to(&pkt, *peer);
                                }
                            }
                        }
                    }
                    NOISE_INNER_REL_ACK => {
                        if let Some(ack) = RelAckFrame::decode(&body) {
                            for raw in stream0.on_ack(ack, now) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                    let _ = socket.try_send_to(&pkt, *peer);
                                }
                            }
                        }
                    }
                    NOISE_INNER_KEEPALIVE => {
                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_KEEPALIVE, &[]) {
                            let _ = socket.try_send_to(&pkt, *peer);
                        }
                    }
                    NOISE_INNER_CLOSE => break 'dir,
                    _ => {}
                }
            }
            _ = async {
                if let Some(dl) = retransmit_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if retransmit_deadline.is_some() => {
                retransmit_deadline = None;
                let now = Instant::now();
                let mut out = stream0.drain_send_packets(now, 32);
                out.extend(stream0.collect_retransmits(now, 32));
                for raw in out {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                        let _ = socket.try_send_to(&pkt, *peer);
                    }
                }
                let loss_pm = cipher.rx_loss_permille(now);
                if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                        let _ = socket.try_send_to(&pkt, *peer);
                    }
                }
            }
        }
    }

    if send_close_on_exit {
        send_noise_close(&socket, *peer, cipher);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_tx_pacer_bounds_reliable_and_dgram_with_priority_drain() {
        let now = Instant::now();
        let mut pacer = RelayTxPacer::with_caps(3, 2, now);

        // Reliable queue is strictly bounded (returns false instead of growing unboundedly).
        assert!(pacer.push_reliable(vec![1]));
        assert!(pacer.push_reliable(vec![2]));
        assert!(pacer.push_reliable(vec![3]));
        assert!(!pacer.push_reliable(vec![4]));

        // Dgram queue drops oldest in O(1) when full.
        pacer.push_dgram(vec![10]);
        pacer.push_dgram(vec![20]);
        pacer.push_dgram(vec![30]); // evicts 10

        // Reliable packets always drain before datagrams (zero HOL blocking).
        assert_eq!(pacer.pop_next(now), Some((true, vec![1])));
        assert_eq!(pacer.pop_next(now), Some((true, vec![2])));
        assert_eq!(pacer.pop_next(now), Some((true, vec![3])));
        assert_eq!(pacer.pop_next(now), Some((false, vec![20])));
        assert_eq!(pacer.pop_next(now), Some((false, vec![30])));
        assert_eq!(pacer.pop_next(now), None);
    }

    #[test]
    fn monotonic_nonce_nat_roaming_ignores_stale_address() {
        let mut highest: Option<u64> = None;
        let mut peer: SocketAddr = "198.51.100.1:1000".parse().unwrap();
        let addr_zero: SocketAddr = "198.51.100.3:3000".parse().unwrap();
        let addr_new: SocketAddr = "198.51.100.2:2000".parse().unwrap();
        let addr_old: SocketAddr = "198.51.100.1:1000".parse().unwrap();

        let mk_hdr = |nonce: u64| {
            let mut b = [0u8; 16];
            b[0] = NOISE_UDP_PKT_DATA;
            b[5..13].copy_from_slice(&nonce.to_be_bytes());
            b
        };

        // First packet with nonce == 0 MUST update peer.
        maybe_update_peer_on_nonce(&mk_hdr(0), addr_zero, &mut highest, &mut peer);
        assert_eq!(peer, addr_zero);
        assert_eq!(highest, Some(0));

        maybe_update_peer_on_nonce(&mk_hdr(10), addr_new, &mut highest, &mut peer);
        assert_eq!(peer, addr_new);
        assert_eq!(highest, Some(10));

        // Out-of-order delayed packet from old address must NOT revert peer.
        maybe_update_peer_on_nonce(&mk_hdr(9), addr_old, &mut highest, &mut peer);
        assert_eq!(peer, addr_new);
        assert_eq!(highest, Some(10));
    }

    #[test]
    fn retransmit_deadline_is_not_starved_by_continuous_loop_wakeups() {
        let mut dl: Option<tokio::time::Instant> = None;
        let t0 = Instant::now();
        update_retransmit_deadline(&mut dl, true, t0);
        let initial = dl.expect("deadline armed");

        // Simulate 2ms datagram wakeups arriving while pending reliable data exists.
        update_retransmit_deadline(&mut dl, true, t0 + Duration::from_millis(2));
        update_retransmit_deadline(&mut dl, true, t0 + Duration::from_millis(10));
        assert_eq!(dl, Some(initial), "armed deadline must never be pushed forward");

        // Clearing pending work disarms deadline.
        update_retransmit_deadline(&mut dl, false, t0 + Duration::from_millis(12));
        assert_eq!(dl, None);
    }

    #[tokio::test]
    async fn stream1_retransmit_fires_during_active_2ms_datagram_traffic() {
        use core_proto::{
            derive_psk_bytes, initiate_0rtt, random_session_id, RelayRegisterPayload,
        };

        let server_priv_pub = core_proto::generate_noise_static_keypair();
        let (server_priv, server_pub) = server_priv_pub;
        let hub = RelayHub::new("retrans-test-tok".to_string());
        let psk = derive_psk_bytes("retrans-test-tok");
        let srv_sock = bind_noise_udp_socket("127.0.0.1:0".parse().unwrap()).unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();
        let (stx, srx) = watch::channel(false);
        let srv_task = tokio::spawn(run_noise_udp_listener(
            srv_sock,
            server_priv,
            server_pub,
            Arc::clone(&hub),
            srx,
        ));

        let now_ms = unix_now_ms();
        // Host registers Control + Media (receives reliable stream1 reply; never ACKs it while sending 2ms dgrams).
        let h_ctrl = RelayRegisterPacket {
            role: core_proto::Role::Host,
            channel: core_proto::Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-rt".into(),
                relay_token: String::new(),
                conn_id: 0,
            },
        }
        .encode()
        .unwrap();
        let h_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (h_pend, h_init) =
            initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms, &h_ctrl).unwrap();
        h_sock.send_to(&h_init, srv_addr).await.unwrap();
        let mut buf = [0u8; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), h_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (h_keys, _, _) = h_pend.complete_handshake(&buf[..n]).unwrap();
        let mut h_cipher = NoiseDataCipher::new(h_keys);

        // Client registers Control so Host can register Media.
        let c_ctrl = RelayRegisterPacket {
            role: core_proto::Role::Client,
            channel: core_proto::Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-rt".into(),
                relay_token: String::new(),
                conn_id: 55,
            },
        }
        .encode()
        .unwrap();
        let c_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (c_pend, c_init) =
            initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms, &c_ctrl).unwrap();
        c_sock.send_to(&c_init, srv_addr).await.unwrap();
        let (n, _) = tokio::time::timeout(Duration::from_secs(2), c_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (c_keys, _, _) = c_pend.complete_handshake(&buf[..n]).unwrap();
        let mut c_cipher = NoiseDataCipher::new(c_keys);

        // Host queues Media registration on stream1 so relay queues RegisteredWaiting reply on stream1.
        let mut h_m = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        h_m.queue_message(
            &RelayRegisterPacket {
                role: core_proto::Role::Host,
                channel: core_proto::Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-rt".into(),
                    relay_token: String::new(),
                    conn_id: 0,
                },
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
        for raw in h_m.drain_send_packets(Instant::now(), 8) {
            let p = h_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
            h_sock.send_to(&p, srv_addr).await.unwrap();
        }

        // Flood 2ms inbound packets/datagrams (without sending REL_ACK for stream1) and verify
        // relay retransmits the unacked stream1 RegisteredWaiting frame within 1.5s.
        let mut stream1_data_rx = 0usize;
        let start = Instant::now();
        let deadline = start + Duration::from_millis(1500);
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        while stream1_data_rx < 2 && Instant::now() < deadline {
            tokio::select! {
                _ = tick.tick() => {
                    if let Ok(p) = h_cipher.encrypt_packet(NOISE_INNER_MEDIA_DGRAM, b"x") {
                        let _ = h_sock.try_send_to(&p, srv_addr);
                    }
                    if let Ok(p) = c_cipher.encrypt_packet(NOISE_INNER_MEDIA_DGRAM, b"y") {
                        let _ = c_sock.try_send_to(&p, srv_addr);
                    }
                }
                res = h_sock.recv_from(&mut buf) => {
                    if let Ok((len, _)) = res {
                        if let Ok((NOISE_INNER_REL_DATA, body)) =
                            h_cipher.decrypt_packet(&buf[..len], Instant::now())
                        {
                            if let Some(frame) = RelDataFrame::decode(&body) {
                                if frame.stream_id == NOISE_STREAM_RELIABLE_MEDIA {
                                    stream1_data_rx += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            stream1_data_rx >= 2,
            "expected stream1 retransmit during 2ms datagram traffic, got {stream1_data_rx} frames"
        );

        let _ = stx.send(true);
        let _ = srv_task.await;
    }
}
