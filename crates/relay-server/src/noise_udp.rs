//! Single-port zero-certificate `Noise-IKpsk2` true 0-RTT pure-UDP relay server.
//!
//! Multiplexes on one UDP port (IPv4 + companion `[::]` IPv6):
//! - `[0x00, b'R', b'P', b'S']` (12B): GeoIP-gated private STUN reflection (zero extra ports)
//! - `0x10` (`PKT_INIT_0RTT`): constant-time `mac1` gate BEFORE DH, ±30s timestamp, 65s anti-replay,
//!   0-byte silent drop on any unauthorized/malformed/replayed packet; supports early `DIR:` JSON
//!   directory RPC/streams AND early `"RP"` session registration right inside `0x10`/`0x11`
//! - `0x12` (`PKT_DATA`): per-session encrypted frames with seamless NAT roaming on valid AEAD tag

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bytes::Bytes;
use core_proto::{
    accept_0rtt, derive_psk_bytes, NoiseDataCipher, NoiseInitReplayCache, NoiseSessionKeys,
    RelAckFrame, RelDataFrame, RelayRegisterPacket, RelayReply, RelayStatus,
    ReliableStreamEndpoint, NOISE_DIR_EARLY_PREFIX, NOISE_INNER_CLOSE, NOISE_INNER_KEEPALIVE,
    NOISE_INNER_MEDIA_DGRAM, NOISE_INNER_REL_ACK, NOISE_INNER_REL_DATA,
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
    preview_tier_to_str, sanitize_host_platform, sanitize_screen_state, DirectoryBroadcastEvent,
    HostPreviewSnapshot, OnlineHostInfo, PeerRegistrationGuard, RelayHub, RelayOutbound,
    MAX_PREVIEW_B64_LEN, MAX_PREVIEW_BYTES,
};
use crate::quic::STUN_REQ_MAGIC;

const STUN_RESP_MAGIC: [u8; 4] = [0x01, b'R', b'P', b'S'];
const STUN_REQ_LEN: usize = 12;
const NOISE_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(70);
const NOISE_ACTOR_TICK: Duration = Duration::from_millis(15);
const PREVIEW_WATCH_INTERVAL_MS: u64 = 1_500;
const MAX_DIRECTORY_NAME_CHARS: usize = 64;
const MAX_DIR_PREAUTH_BYTES: usize = 8 * 1024;
const MAX_NOISE_SESSIONS: usize = 2048;
const RELAY_TX_BURST_PKTS: usize = 8;
const RELAY_TX_PACE_INTERVAL: Duration = Duration::from_millis(1);
const MAX_RELAY_PACED_PKTS: usize = 1024;

fn push_relay_paced(queue: &mut VecDeque<(bool, Vec<u8>)>, is_reliable: bool, pkt: Vec<u8>) {
    if queue.len() >= MAX_RELAY_PACED_PKTS {
        if let Some(pos) = queue.iter().position(|(rel, _)| !*rel) {
            queue.remove(pos);
        } else if !is_reliable {
            return;
        }
    }
    queue.push_back((is_reliable, pkt));
}

async fn flush_relay_paced(
    socket: &UdpSocket,
    peer: SocketAddr,
    queue: &mut VecDeque<(bool, Vec<u8>)>,
    next_pace_at: &mut Option<tokio::time::Instant>,
) {
    let mut sent = 0usize;
    while sent < RELAY_TX_BURST_PKTS {
        let Some((_, pkt)) = queue.pop_front() else {
            break;
        };
        let _ = socket.send_to(&pkt, peer).await;
        sent += 1;
    }
    *next_pace_at = if queue.is_empty() {
        None
    } else {
        Some(tokio::time::Instant::now() + RELAY_TX_PACE_INTERVAL)
    };
}

async fn flush_relay_paced_if_due(
    socket: &UdpSocket,
    peer: SocketAddr,
    queue: &mut VecDeque<(bool, Vec<u8>)>,
    next_pace_at: &mut Option<tokio::time::Instant>,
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
        flush_relay_paced(socket, peer, queue, next_pace_at).await;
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

type NoiseSessionMap = Arc<StdMutex<HashMap<u32, mpsc::Sender<(SocketAddr, Vec<u8>)>>>>;

struct SessionTableGuard {
    sessions: NoiseSessionMap,
    server_sid: u32,
}
impl Drop for SessionTableGuard {
    fn drop(&mut self) {
        self.sessions.lock().unwrap().remove(&self.server_sid);
    }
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

/// Runs the single-port `Noise-IKpsk2` UDP server listener loop.
pub async fn run_noise_udp_listener(
    socket: Arc<UdpSocket>,
    server_priv: [u8; 32],
    server_pub: [u8; 32],
    hub: Arc<RelayHub>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let sessions: NoiseSessionMap = Arc::new(StdMutex::new(HashMap::new()));
    let mut replay_cache = NoiseInitReplayCache::new();
    let mut token_epoch_rx = hub.subscribe_token_epoch();
    let mut active_psk = derive_psk_bytes(&hub.current_token());
    let mut rx_buf = vec![0u8; 2048];

    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            ep = token_epoch_rx.changed() => {
                if ep.is_ok() {
                    active_psk = derive_psk_bytes(&hub.current_token());
                }
            }
            recv_res = socket.recv_from(&mut rx_buf) => {
                let (n, peer) = match recv_res {
                    Ok(v) => v,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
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

                // 2. Private self-hosted STUN reflection on the exact same UDP port.
                if n == STUN_REQ_LEN && pkt[0..4] == STUN_REQ_MAGIC {
                    let reply = encode_stun_reply(&pkt[4..12], peer);
                    let _ = socket.send_to(&reply, peer).await;
                    continue;
                }

                // 3. `PKT_DATA` (`0x12`) fast dispatch by `server_sid`.
                if pkt[0] == NOISE_UDP_PKT_DATA && n >= 13 {
                    let sid = u32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
                    let tx_opt = sessions.lock().unwrap().get(&sid).cloned();
                    if let Some(tx) = tx_opt {
                        let _ = tx.try_send((peer, pkt.to_vec()));
                    }
                    continue;
                }

                // 4. `PKT_INIT_0RTT` (`0x10`) — constant-time mac1 gate, anti-replay, 0-byte drop on reject!
                if pkt[0] == NOISE_UDP_PKT_INIT_0RTT {
                    if sessions.lock().unwrap().len() >= MAX_NOISE_SESSIONS {
                        continue;
                    }
                    let Some(accepted) = accept_0rtt(
                        &server_priv,
                        &server_pub,
                        &active_psk,
                        &mut replay_cache,
                        pkt,
                        unix_now_ms(),
                        Instant::now(),
                    ) else {
                        hub.record_rejected_auth_for_ip(peer_ip);
                        continue;
                    };

                    let sock = Arc::clone(&socket);
                    let hub_c = Arc::clone(&hub);
                    let sessions_c = Arc::clone(&sessions);
                    let early = accepted.early_payload.clone();
                    tokio::spawn(async move {
                        handle_accepted_session(sock, peer, peer_ip, accepted, early, hub_c, sessions_c).await;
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
    hub: Arc<RelayHub>,
    sessions: NoiseSessionMap,
) {
    let Some(conn_permit) = hub.try_acquire_connection(peer_ip) else {
        return;
    };
    let _permit = conn_permit;

    let server_sid = accepted.server_sid;

    // Fast 0-RTT path for single-shot directory RPC (`list_hosts`, `get_geo_policy`, `set_geo_policy`).
    if let Some(json_bytes) = early_payload.strip_prefix(NOISE_DIR_EARLY_PREFIX) {
        if json_bytes.len() <= MAX_DIR_PREAUTH_BYTES {
            if let Ok(text) = std::str::from_utf8(json_bytes) {
                if let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) {
                    if !token_matches_noise_psk(&hub, &req.relay_token) {
                        let resp_json = json!({ "ok": false, "error": "invalid relay_token" }).to_string();
                        if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), resp_json.as_bytes()) {
                            let _ = socket.send_to(&pkt, peer).await;
                        }
                        return;
                    }
                    if matches!(
                        req.action.as_str(),
                        "list_hosts" | "get_geo_policy" | "set_geo_policy"
                    ) {
                        let resp_json = execute_oneshot_dir_action(req, &hub).await.to_string();
                        if let Ok(pkt) = accepted.encode_init_resp(unix_now_ms(), resp_json.as_bytes()) {
                            let _ = socket.send_to(&pkt, peer).await;
                        }
                        return;
                    }
                    // Persistent directory stream (`watch_directory` or `announce_host`) with 0-RTT reply!
                    let (pkt_tx, pkt_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(128);
                    sessions.lock().unwrap().insert(server_sid, pkt_tx);
                    let _sess_guard = SessionTableGuard {
                        sessions: Arc::clone(&sessions),
                        server_sid,
                    };
                    let (init_resp_json, mode) = begin_persistent_dir_stream(req, &hub);
                    let Ok(resp_pkt) =
                        accepted.encode_init_resp(unix_now_ms(), init_resp_json.as_bytes())
                    else {
                        return;
                    };
                    let _ = socket.send_to(&resp_pkt, peer).await;
                    let mut cipher = NoiseDataCipher::new(accepted.into_session_keys());
                    if let Some(m) = mode {
                        run_persistent_dir_loop(socket, &mut peer, &mut cipher, pkt_rx, hub, m).await;
                    }
                    return;
                }
            }
        }
    }

    // Register session in dispatch table for subsequent `0x12` packets.
    let (pkt_tx, mut pkt_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(2048);
    sessions.lock().unwrap().insert(server_sid, pkt_tx);
    let _sess_guard = SessionTableGuard {
        sessions: Arc::clone(&sessions),
        server_sid,
    };

    // Fast 0-RTT path for `"RP"` Control registration inside `0x10`!
    let mut initial_ctrl_peer = None;
    let mut early_resp_bytes = Vec::new();
    let dgram_conn_id_opt;
    let (dgram_out_tx, mut dgram_out_rx) = mpsc::channel::<Bytes>(1024);
    let _dgram_guard;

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
                let conn_id = hub.register_noise_dgram_conn(dgram_out_tx.clone());
                dgram_conn_id_opt = Some(conn_id);
                _dgram_guard = Some(NoiseDgramGuard {
                    hub: Arc::clone(&hub),
                    conn_id,
                });
                let reg = hub.register_with_transport(&pkt, Some(conn_id));
                if let Ok(enc) = reg.initial_reply.encode() {
                    early_resp_bytes = enc;
                }
                if reg.accepted {
                    initial_ctrl_peer = Some((pkt.role, pkt.payload.room_id, pkt.payload.conn_id, reg));
                } else {
                    if let Ok(resp_pkt) = accepted.encode_init_resp(unix_now_ms(), &early_resp_bytes) {
                        let _ = socket.send_to(&resp_pkt, peer).await;
                    }
                    return;
                }
            } else {
                dgram_conn_id_opt = None;
                _dgram_guard = None;
            }
        } else {
            dgram_conn_id_opt = None;
            _dgram_guard = None;
        }
    } else {
        dgram_conn_id_opt = None;
        _dgram_guard = None;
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
    let mut ctrl_conn_id = dgram_conn_id_opt;
    let mut _lazy_dgram_guard = _dgram_guard;

    if let Some((_role, _room_id, _logical_conn_id, reg)) = initial_ctrl_peer {
        _ctrl_guard = Some(PeerRegistrationGuard::new(Arc::clone(&hub), reg.peer_id));
        ctrl_rx = Some(reg.rx);
        ctrl_target = Some(reg.target_slot);
    }

    let mut media_rx: Option<mpsc::Receiver<RelayOutbound>> = None;
    let mut media_target: Option<Arc<StdMutex<crate::hub::RouteTarget>>> = None;
    let mut _media_guard: Option<PeerRegistrationGuard> = None;

    let mut last_rx = Instant::now();
    let mut paced_tx: VecDeque<(bool, Vec<u8>)> = VecDeque::new();
    let mut next_pace_at: Option<tokio::time::Instant> = None;
    let mut tick = tokio::time::interval(NOISE_ACTOR_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut token_epoch_rx = hub.subscribe_token_epoch();
    let initial_epoch = *token_epoch_rx.borrow();
    let mut closing = false;

    loop {
        tokio::select! {
            biased;
            _ = token_epoch_rx.changed(), if *token_epoch_rx.borrow() != initial_epoch => {
                break;
            }
            _ = async {
                if let Some(dl) = next_pace_at {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if next_pace_at.is_some() => {
                flush_relay_paced(&socket, peer, &mut paced_tx, &mut next_pace_at).await;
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
                            let _ = stream0.queue_message(&enc);
                            flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                        }
                    }
                    Some(RelayOutbound::Data(bytes)) => {
                        let _ = stream0.queue_message(&bytes);
                        flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                    }
                    Some(RelayOutbound::Close(opt_r)) => {
                        if let Some(r) = opt_r {
                            if let Ok(enc) = r.encode() {
                                let _ = stream0.queue_message(&enc);
                                flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 16).await;
                            }
                        }
                        closing = true;
                        break;
                    }
                    None => break,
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
                            let _ = stream1.queue_message(&enc);
                            for raw in stream1.drain_send_packets(Instant::now(), 48) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                    push_relay_paced(&mut paced_tx, true, pkt);
                                }
                            }
                            flush_relay_paced_if_due(&socket, peer, &mut paced_tx, &mut next_pace_at).await;
                        }
                    }
                    Some(RelayOutbound::Data(bytes)) => {
                        let _ = stream1.queue_message(&bytes);
                        for raw in stream1.drain_send_packets(Instant::now(), 48) {
                            if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                push_relay_paced(&mut paced_tx, true, pkt);
                            }
                        }
                        flush_relay_paced_if_due(&socket, peer, &mut paced_tx, &mut next_pace_at).await;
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
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_MEDIA_DGRAM, &dgram) {
                        push_relay_paced(&mut paced_tx, false, pkt);
                    }
                    flush_relay_paced_if_due(&socket, peer, &mut paced_tx, &mut next_pace_at).await;
                }
            }
            in_opt = pkt_rx.recv() => {
                let Some((src_addr, raw_pkt)) = in_opt else {
                    break;
                };
                let now = Instant::now();
                let Ok((inner_type, body)) = cipher.decrypt_packet(&raw_pkt, now) else {
                    continue;
                };
                // Seamless NAT roaming: only updates after AEAD verification passes.
                peer = src_addr;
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
                                            warn!("disconnecting peer attempting to forward forged RelayReply over Noise-UDP");
                                            closing = true;
                                            break;
                                        }
                                        if let Some(peer_tx) = hub.take_forward_target(target, &payload) {
                                            let _ = peer_tx.try_send(RelayOutbound::Data(payload));
                                        }
                                        continue;
                                    }
                                    // Deferred registration after empty Dual-Stack probe.
                                    if let Some(json_bytes) = msg.strip_prefix(NOISE_DIR_EARLY_PREFIX) {
                                        if let Ok(text) = std::str::from_utf8(json_bytes) {
                                            if let Ok(req) = serde_json::from_str::<DirectoryRequest>(text) {
                                                if !token_matches_noise_psk(&hub, &req.relay_token) {
                                                    let err = json!({ "ok": false, "error": "invalid relay_token" }).to_string();
                                                    let _ = stream0.queue_message(err.as_bytes());
                                                    flush_reliable_stream(&socket, peer, &mut cipher, &mut stream0, 32).await;
                                                    continue;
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
                                                            socket, &mut peer, &mut cipher, &mut stream0, pkt_rx, hub, m,
                                                        ).await;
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
                                                closing = true;
                                                continue;
                                            }
                                            let cid = hub.register_noise_dgram_conn(dgram_out_tx.clone());
                                            ctrl_conn_id = Some(cid);
                                            _lazy_dgram_guard = Some(NoiseDgramGuard {
                                                hub: Arc::clone(&hub),
                                                conn_id: cid,
                                            });
                                            let reg = hub.register_with_transport(&reg_pkt, Some(cid));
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
                                                closing = true;
                                            }
                                        }
                                    }
                                }
                            }
                            let loss_pm = cipher.rx_loss_permille(now);
                            if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                                    let _ = socket.send_to(&pkt, peer).await;
                                }
                            }
                        } else if sid == NOISE_STREAM_RELIABLE_MEDIA {
                            if stream1.on_data(frame).is_ok() {
                                while let Some(msg) = stream1.pop_message() {
                                    if let Some(target) = media_target.as_ref() {
                                        let payload = Bytes::from(msg);
                                        if payload.len() >= 2 && payload[0..2] == core_proto::RELAY_REPLY_MAGIC {
                                            warn!("disconnecting peer attempting to forward forged RelayReply over Noise-UDP media");
                                            closing = true;
                                            break;
                                        }
                                        if let Some(peer_tx) = hub.take_forward_target(target, &payload) {
                                            if let Err(mpsc::error::TrySendError::Full(m)) =
                                                peer_tx.try_send(RelayOutbound::Data(payload))
                                            {
                                                let _ = tokio::time::timeout(
                                                    Duration::from_millis(50),
                                                    peer_tx.send(m),
                                                )
                                                .await;
                                            }
                                        }
                                        continue;
                                    }
                                    if let Ok(reg_pkt) = RelayRegisterPacket::decode(&msg) {
                                        if reg_pkt.channel == core_proto::Channel::Media {
                                            if !token_matches_noise_psk(&hub, &reg_pkt.payload.relay_token) {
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
                                            let reg = hub.register_with_transport(&reg_pkt, ctrl_conn_id);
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
                                    let _ = socket.send_to(&pkt, peer).await;
                                }
                            }
                        }
                    }
                    NOISE_INNER_REL_ACK => {
                        if let Some(ack) = RelAckFrame::decode(&body) {
                            if ack.stream_id == NOISE_STREAM_CONTROL_OR_DIR {
                                for raw in stream0.on_ack(ack, now) {
                                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                        let _ = socket.send_to(&pkt, peer).await;
                                    }
                                }
                            } else if ack.stream_id == NOISE_STREAM_RELIABLE_MEDIA {
                                let fast = stream1.on_ack(ack, now);
                                if !fast.is_empty() {
                                    for raw in fast {
                                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                            push_relay_paced(&mut paced_tx, true, pkt);
                                        }
                                    }
                                    flush_relay_paced_if_due(&socket, peer, &mut paced_tx, &mut next_pace_at).await;
                                }
                            }
                        }
                    }
                    NOISE_INNER_MEDIA_DGRAM => {
                        // Zero-copy unreliable datagram media forward between paired Noise-UDP sessions.
                        if let Some(cid) = ctrl_conn_id {
                            if let Some(peer_tx) = hub.lookup_noise_media_peer(cid) {
                                let _ = peer_tx.try_send(Bytes::from(body));
                            }
                        }
                    }
                    NOISE_INNER_KEEPALIVE => {
                        let reply_body = if body.len() >= 2 {
                            let peer_loss = u16::from_be_bytes([body[0], body[1]]);
                            let combined = if let Some(cid) = ctrl_conn_id {
                                hub.update_noise_rx_loss(cid, peer_loss);
                                cipher
                                    .rx_loss_permille(now)
                                    .max(hub.lookup_noise_peer_rx_loss(cid))
                            } else {
                                cipher.rx_loss_permille(now).max(peer_loss)
                            };
                            combined.to_be_bytes().to_vec()
                        } else {
                            Vec::new()
                        };
                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_KEEPALIVE, &reply_body) {
                            let _ = socket.send_to(&pkt, peer).await;
                        }
                    }
                    NOISE_INNER_CLOSE => {
                        closing = true;
                        break;
                    }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                if closing || now.saturating_duration_since(last_rx) >= NOISE_SESSION_IDLE_TIMEOUT {
                    break;
                }
                let mut c_out = stream0.drain_send_packets(now, 32);
                c_out.extend(stream0.collect_retransmits(now, 32));
                for raw in c_out {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                        let _ = socket.send_to(&pkt, peer).await;
                    }
                }
                let mut m_out = stream1.drain_send_packets(now, 48);
                m_out.extend(stream1.collect_retransmits(now, 48));
                if !m_out.is_empty() {
                    for raw in m_out {
                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                            push_relay_paced(&mut paced_tx, true, pkt);
                        }
                    }
                    flush_relay_paced_if_due(&socket, peer, &mut paced_tx, &mut next_pace_at).await;
                }
                let loss_pm = cipher.rx_loss_permille(now);
                if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                        let _ = socket.send_to(&pkt, peer).await;
                    }
                }
                if let Some(ack) = stream1.take_ack_if_dirty(loss_pm) {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                        let _ = socket.send_to(&pkt, peer).await;
                    }
                }
            }
        }
    }
    let _ = closing;
}

enum PersistentDirMode {
    Watch { _guard: DirectoryWatcherGuard },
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
            (resp, Some(PersistentDirMode::Watch { _guard: guard }))
        }
        "announce_host" => {
            let room_id = req.room_id.trim().to_string();
            if room_id.is_empty() || req.host_id_pub_hex.trim().len() != 64 {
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
                host_id_pub_hex: req.host_id_pub_hex.clone(),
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

async fn run_persistent_dir_loop(
    socket: Arc<UdpSocket>,
    peer: &mut SocketAddr,
    cipher: &mut NoiseDataCipher,
    pkt_rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    hub: Arc<RelayHub>,
    mode: PersistentDirMode,
) {
    let mut stream0 = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
    run_persistent_dir_loop_with_stream(socket, peer, cipher, &mut stream0, pkt_rx, hub, mode).await;
}

async fn run_persistent_dir_loop_with_stream(
    socket: Arc<UdpSocket>,
    peer: &mut SocketAddr,
    cipher: &mut NoiseDataCipher,
    stream0: &mut ReliableStreamEndpoint,
    mut pkt_rx: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    hub: Arc<RelayHub>,
    mut mode: PersistentDirMode,
) {
    let mut dir_events_rx = hub.subscribe_directory_events();
    let mut watch_state_rx = hub.subscribe_preview_watch_state();
    let mut epoch_rx = hub.subscribe_token_epoch();
    let initial_epoch = *epoch_rx.borrow();
    let mut last_rx = Instant::now();
    let mut tick = tokio::time::interval(NOISE_ACTOR_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Send cached previews immediately to new watchers.
    if matches!(mode, PersistentDirMode::Watch { .. }) {
        for snap in hub.list_host_previews() {
            let msg = json!({ "ok": true, "event": "preview", "preview": snap }).to_string();
            let _ = stream0.queue_message(msg.as_bytes());
        }
        flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
    }

    loop {
        tokio::select! {
            biased;
            _ = epoch_rx.changed(), if *epoch_rx.borrow() != initial_epoch => break,
            ev = dir_events_rx.recv(), if matches!(mode, PersistentDirMode::Watch { .. }) => {
                match ev {
                    Ok(DirectoryBroadcastEvent::HostsUpdated) => {
                        let msg = json!({ "ok": true, "event": "hosts", "hosts": hub.list_online_hosts() }).to_string();
                        let _ = stream0.queue_message(msg.as_bytes());
                        flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                    }
                    Ok(DirectoryBroadcastEvent::PreviewUpdated(snap)) => {
                        let msg = json!({ "ok": true, "event": "preview", "preview": snap }).to_string();
                        let _ = stream0.queue_message(msg.as_bytes());
                        flush_reliable_stream(&socket, *peer, cipher, stream0, 48).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let msg = json!({ "ok": true, "event": "hosts", "hosts": hub.list_online_hosts() }).to_string();
                        let _ = stream0.queue_message(msg.as_bytes());
                        flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            ws_ch = watch_state_rx.changed(), if matches!(mode, PersistentDirMode::Announce { .. }) => {
                if ws_ch.is_err() { break; }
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
                let Some((src_addr, raw_pkt)) = in_opt else { break; };
                let now = Instant::now();
                let Ok((inner_type, body)) = cipher.decrypt_packet(&raw_pkt, now) else { continue; };
                *peer = src_addr;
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
                                        return;
                                    }
                                    if let PersistentDirMode::Announce { dir_id, room_id, current, .. } = &mut mode {
                                        match req.action.as_str() {
                                            "announce_host" => {
                                                if !req.host_name.trim().is_empty() {
                                                    current.host_name = req.host_name.trim().chars().take(MAX_DIRECTORY_NAME_CHARS).collect();
                                                }
                                                current.width = req.width;
                                                current.height = req.height;
                                                current.fps = req.fps;
                                                current.in_session = req.in_session;
                                                current.active_client_name = sanitize_opt_client_name(req.active_client_name);
                                                current.locked = req.locked;
                                                current.screen_state = sanitize_screen_state(req.screen_state.as_deref().unwrap_or("unknown"));
                                                if req.platform.is_some() {
                                                    current.platform = sanitize_host_platform(req.platform.as_deref());
                                                }
                                                let _ = hub.announce_host(*dir_id, current.as_ref().clone());
                                                let ack = json!({ "ok": true }).to_string();
                                                let _ = stream0.queue_message(ack.as_bytes());
                                                flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                                            }
                                            "preview_frame" => {
                                                let preview_b64 = req.preview_b64.filter(|s| s.len() <= MAX_PREVIEW_B64_LEN);
                                                let snap = HostPreviewSnapshot {
                                                    room_id: room_id.clone(),
                                                    host_id_pub_hex: current.host_id_pub_hex.clone(),
                                                    screen_state: sanitize_screen_state(req.screen_state.as_deref().unwrap_or("unknown")),
                                                    locked: req.locked,
                                                    width: req.width,
                                                    height: req.height,
                                                    captured_at_ms: if req.captured_at_ms == 0 { unix_now_ms() } else { req.captured_at_ms },
                                                    preview_b64,
                                                };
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
                                    } else if req.action == "keepalive" {
                                        let ack = json!({ "ok": true }).to_string();
                                        let _ = stream0.queue_message(ack.as_bytes());
                                        flush_reliable_stream(&socket, *peer, cipher, stream0, 32).await;
                                    }
                                }
                            }
                            let loss_pm = cipher.rx_loss_permille(now);
                            if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                                    let _ = socket.send_to(&pkt, *peer).await;
                                }
                            }
                        }
                    }
                    NOISE_INNER_REL_ACK => {
                        if let Some(ack) = RelAckFrame::decode(&body) {
                            for raw in stream0.on_ack(ack, now) {
                                if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                                    let _ = socket.send_to(&pkt, *peer).await;
                                }
                            }
                        }
                    }
                    NOISE_INNER_KEEPALIVE => {
                        if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_KEEPALIVE, &[]) {
                            let _ = socket.send_to(&pkt, *peer).await;
                        }
                    }
                    NOISE_INNER_CLOSE => break,
                    _ => {}
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                if now.saturating_duration_since(last_rx) >= NOISE_SESSION_IDLE_TIMEOUT {
                    break;
                }
                let mut out = stream0.drain_send_packets(now, 32);
                out.extend(stream0.collect_retransmits(now, 32));
                for raw in out {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw) {
                        let _ = socket.send_to(&pkt, *peer).await;
                    }
                }
                let loss_pm = cipher.rx_loss_permille(now);
                if let Some(ack) = stream0.take_ack_if_dirty(loss_pm) {
                    if let Ok(pkt) = cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()) {
                        let _ = socket.send_to(&pkt, *peer).await;
                    }
                }
            }
        }
    }
}
