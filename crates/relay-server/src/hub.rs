use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use core_proto::{
    Channel, RelayRegisterPacket, RelayReply, RelayStatus, Role, NOISE_NO_DGRAM_CAP_TAG,
    RELAY_REPLY_MAGIC,
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};

use crate::geo::{GeoAccessGuard, GeoPolicyMode, GeoPolicyStatus};

const CONTROL_OUTBOUND_CAP: usize = 512;
/// Tight anti-bufferbloat media queue cap aligned with `MAX_EARLY_HOST_MEDIA_FRAMES` (32 frames)
/// so early buffered host media frames never drop mid-GOP when a client attaches.
const MEDIA_OUTBOUND_CAP: usize = 128;
const MAX_PENDING_CLIENTS_PER_ROOM: usize = 16;
const MAX_EXTRA_PAIRS_PER_ROOM: usize = 16;
const MAX_EARLY_HOST_MEDIA_FRAMES: usize = 32;
const MAX_EARLY_HOST_MEDIA_BYTES: usize = 1024 * 1024;
pub const MAX_ACTIVE_ROOMS: usize = 1024;
pub const MAX_ONLINE_HOSTS: usize = 256;
pub const MAX_PREVIEW_BYTES: usize = 256 * 1024;
pub const MAX_PREVIEW_B64_LEN: usize = 360 * 1024;
pub const PREVIEW_TIER_STANDARD: u8 = 1;
pub const PREVIEW_TIER_HD: u8 = 2;
pub const PREVIEW_TIER_ULTRA: u8 = 3;

pub fn sanitize_preview_quality(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "standard" => "standard",
        "ultra" => "ultra",
        _ => "hd",
    }
}

pub fn preview_quality_to_tier(raw: &str) -> u8 {
    match sanitize_preview_quality(raw) {
        "standard" => PREVIEW_TIER_STANDARD,
        "ultra" => PREVIEW_TIER_ULTRA,
        _ => PREVIEW_TIER_HD,
    }
}

pub fn preview_tier_to_str(tier: u8) -> &'static str {
    match tier {
        PREVIEW_TIER_STANDARD => "standard",
        PREVIEW_TIER_ULTRA => "ultra",
        _ => "hd",
    }
}
pub const DIRECTORY_EVENT_BROADCAST_CAP: usize = 64;
pub const DEFAULT_MAX_CONCURRENT_CONNS: usize = 1024;
pub const DEFAULT_MAX_CONNS_PER_IP: usize = 64;
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(10);
const AUTH_FAIL_PRUNE_INTERVAL: Duration = Duration::from_secs(1);
pub const DEFAULT_MAX_AUTH_FAILURES_PER_IP: usize = 40;
const MAX_TRACKED_AUTH_IPS: usize = 4096;
const PREVIEW_CACHE_IDLE_TTL: Duration = Duration::from_secs(30);
pub const NOISE_LOSS_MAX_PM: u16 = 1000;
pub const NOISE_LOSS_STALE_MS: u64 = 10_000;

/// Packs clamped `(loss_pm, updated_at_ms)` into a single lock-free `u64`.
#[inline]
pub fn pack_loss_pm(loss_pm: u16, now_ms: u64) -> u64 {
    let clamped = loss_pm.min(NOISE_LOSS_MAX_PM) as u64;
    let ts48 = now_ms & 0x0000_FFFF_FFFF_FFFF;
    (clamped << 48) | ts48
}

/// Unpacks `loss_pm` from a packed `AtomicU64`, returning `0` if empty or older than 10s.
#[inline]
pub fn unpack_fresh_loss_pm(packed: u64, now_ms: u64) -> u16 {
    if packed == 0 {
        return 0;
    }
    let loss = ((packed >> 48) as u16).min(NOISE_LOSS_MAX_PM);
    let ts48 = packed & 0x0000_FFFF_FFFF_FFFF;
    let now48 = now_ms & 0x0000_FFFF_FFFF_FFFF;
    if now48.saturating_sub(ts48) > NOISE_LOSS_STALE_MS {
        return 0;
    }
    loss
}

/// Cached peer datagram link published per-connection via `watch` to eliminate global locks
/// on the Noise-UDP datagram forwarding hot path.
#[derive(Clone)]
pub struct NoisePeerLink {
    pub tx: mpsc::Sender<Bytes>,
    pub rx_loss: Arc<AtomicU64>,
}

struct AuthFailEntry {
    gen: u64,
    hits: VecDeque<Instant>,
}

/// Bounded per-IP auth failure window with throttled pruning and O(1) amortized FIFO eviction.
pub struct AuthFailLimiter {
    map: HashMap<IpAddr, AuthFailEntry>,
    fifo: VecDeque<(IpAddr, u64)>,
    next_gen: u64,
    last_prune: Instant,
    max_failures_per_ip: usize,
    window: Duration,
    max_tracked_ips: usize,
}

impl AuthFailLimiter {
    pub fn new(max_failures_per_ip: usize) -> Self {
        Self {
            map: HashMap::new(),
            fifo: VecDeque::new(),
            next_gen: 1,
            last_prune: Instant::now(),
            max_failures_per_ip: max_failures_per_ip.max(1),
            window: AUTH_FAIL_WINDOW,
            max_tracked_ips: MAX_TRACKED_AUTH_IPS,
        }
    }

    pub fn is_limited(&mut self, ip: IpAddr, now: Instant) -> bool {
        let Some(entry) = self.map.get_mut(&ip) else {
            return false;
        };
        while entry
            .hits
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > self.window)
        {
            entry.hits.pop_front();
        }
        let limited = entry.hits.len() >= self.max_failures_per_ip;
        if entry.hits.is_empty() {
            self.map.remove(&ip);
        }
        limited
    }

    fn evict_oldest_o1(&mut self) {
        while let Some((cand, gen)) = self.fifo.pop_front() {
            if self.map.get(&cand).is_some_and(|e| e.gen == gen) {
                self.map.remove(&cand);
                return;
            }
        }
    }

    pub fn record_failure(&mut self, ip: IpAddr, now: Instant) {
        if self.map.len() >= self.max_tracked_ips && !self.map.contains_key(&ip) {
            if now.saturating_duration_since(self.last_prune) >= AUTH_FAIL_PRUNE_INTERVAL {
                let win = self.window;
                self.map.retain(|_, e| {
                    e.hits
                        .back()
                        .is_some_and(|t| now.saturating_duration_since(*t) <= win)
                });
                self.last_prune = now;
            }
            while self.map.len() >= self.max_tracked_ips {
                let prev_len = self.map.len();
                self.evict_oldest_o1();
                if self.map.len() == prev_len {
                    break;
                }
            }
        }
        if self.fifo.len() > self.max_tracked_ips.saturating_mul(4) {
            let map = &self.map;
            self.fifo
                .retain(|(cand, gen)| map.get(cand).is_some_and(|e| e.gen == *gen));
        }
        let entry = self.map.entry(ip).or_insert_with(|| {
            let gen = self.next_gen;
            self.next_gen = self.next_gen.wrapping_add(1);
            self.fifo.push_back((ip, gen));
            AuthFailEntry {
                gen,
                hits: VecDeque::new(),
            }
        });
        while entry
            .hits
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > self.window)
        {
            entry.hits.pop_front();
        }
        entry.hits.push_back(now);
    }
}

mod serde_opt_arc_str {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(val: &Option<Arc<str>>, ser: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match val {
            Some(s) => ser.serialize_some(s.as_ref()),
            None => ser.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(de: D) -> Result<Option<Arc<str>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(de)?;
        Ok(opt.map(Arc::from))
    }
}

#[derive(Debug)]
pub enum RouteTarget {
    Unlinked,
    BufferingHostMedia {
        frames: VecDeque<Bytes>,
        total_bytes: usize,
    },
    Linked(mpsc::Sender<RelayOutbound>),
}

#[derive(Debug, Clone)]
pub enum RelayOutbound {
    /// Initial handshake reply (raw on QUIC, Binary WS message on WSS).
    InitialReply(RelayReply),
    /// Post-handshake notice on Control (length-prefixed on QUIC, Binary WS message on WSS).
    NoticeReply(RelayReply),
    /// Opaque forwarded record bytes.
    Data(Bytes),
    /// Close the peer stream/socket cleanly (optionally delivering one final Control reply first).
    Close(Option<RelayReply>),
}

#[derive(Clone)]
struct PeerHandle {
    peer_id: u64,
    role: Role,
    channel: Channel,
    conn_id: u64,
    quic_conn_id: Option<u64>,
    is_raw_tcp: bool,
    tx: mpsc::Sender<RelayOutbound>,
    target_slot: Arc<Mutex<RouteTarget>>,
}

impl PeerHandle {
    fn link_side(
        slot: &Arc<Mutex<RouteTarget>>,
        peer_tx: &mpsc::Sender<RelayOutbound>,
        bytes_relayed: &AtomicU64,
    ) {
        let mut guard = slot.lock().unwrap();
        let prev = std::mem::replace(&mut *guard, RouteTarget::Linked(peer_tx.clone()));
        if let RouteTarget::BufferingHostMedia { mut frames, .. } = prev {
            while let Some(frame) = frames.pop_front() {
                let len = frame.len() as u64;
                if peer_tx.try_send(RelayOutbound::Data(frame)).is_ok() {
                    bytes_relayed.fetch_add(len, Ordering::Relaxed);
                }
            }
        }
    }

    fn link_with(&self, other: &PeerHandle, bytes_relayed: &AtomicU64) {
        Self::link_side(&self.target_slot, &other.tx, bytes_relayed);
        Self::link_side(&other.target_slot, &self.tx, bytes_relayed);
    }

    fn unlink(&self) {
        *self.target_slot.lock().unwrap() = RouteTarget::Unlinked;
    }

    fn send_notice(&self, status: RelayStatus, reason: &str) {
        if self.channel == Channel::Control {
            let _ = self.tx.try_send(RelayOutbound::NoticeReply(RelayReply {
                status,
                reason: reason.to_string(),
            }));
        }
    }

    fn send_peer_paired_notice(&self, peer_conn_id: u64, no_dgram: bool) {
        if self.channel == Channel::Control {
            let mut reply = if self.role == Role::Host {
                RelayReply::with_peer_conn_id(RelayStatus::PeerPaired, "peer paired", peer_conn_id)
            } else {
                RelayReply {
                    status: RelayStatus::PeerPaired,
                    reason: "peer paired".to_string(),
                }
            };
            if no_dgram && self.quic_conn_id.is_some() {
                append_no_dgram_tag(&mut reply.reason);
            }
            let _ = self.tx.try_send(RelayOutbound::NoticeReply(reply));
        }
    }

    fn send_close(&self, final_reply: Option<(RelayStatus, &str)>) {
        self.unlink();
        let reply = if self.channel == Channel::Control {
            final_reply.map(|(status, reason)| RelayReply {
                status,
                reason: reason.to_string(),
            })
        } else {
            None
        };
        let _ = self.tx.try_send(RelayOutbound::Close(reply));
    }
}

fn append_no_dgram_tag(reason: &mut String) {
    if !reason.contains(NOISE_NO_DGRAM_CAP_TAG) {
        if !reason.is_empty() {
            reason.push(';');
        }
        reason.push_str(NOISE_NO_DGRAM_CAP_TAG);
    }
}

fn is_cross_transport_no_dgram(a: &PeerHandle, b: &PeerHandle) -> bool {
    a.quic_conn_id.is_some() != b.quic_conn_id.is_some()
}

struct ControlPair {
    host: PeerHandle,
    client: PeerHandle,
    conn_id: u64,
    from_standby: bool,
    media_ever_bound: bool,
}

/// Payload handed over on Raw TCP Media zero-copy pairing: the second peer's socket together with
/// its pre-authenticated `MediaBound` `RelayReply` + `RawTcpServerProof` bytes and its held permit.
pub struct RawTcpMediaHandoff {
    pub stream: TcpStream,
    pub bound_reply_wire: Vec<u8>,
    pub permit: Option<ConnectionPermit>,
}

#[derive(Default)]
struct RoomState {
    host_standby: Option<PeerHandle>,
    host_by_conn: HashMap<u64, PeerHandle>,
    active_pair: Option<ControlPair>,
    extra_pairs: HashMap<u64, ControlPair>,
    pending_clients: VecDeque<PeerHandle>,
    waiting_host_media: HashMap<u64, PeerHandle>,
    waiting_client_media: HashMap<u64, PeerHandle>,
    media_pairs: HashMap<u64, (PeerHandle, PeerHandle)>,
    raw_media_waiters: HashMap<(u64, Role), oneshot::Sender<RawTcpMediaHandoff>>,
    raw_media_cancels: HashMap<u64, watch::Sender<bool>>,
}

impl RoomState {
    fn is_empty(&self) -> bool {
        self.host_standby.is_none()
            && self.host_by_conn.is_empty()
            && self.active_pair.is_none()
            && self.extra_pairs.is_empty()
            && self.pending_clients.is_empty()
            && self.waiting_host_media.is_empty()
            && self.waiting_client_media.is_empty()
            && self.media_pairs.is_empty()
            && self.raw_media_waiters.is_empty()
            && self.raw_media_cancels.is_empty()
    }

    fn has_control_context(&self, role: Role, conn_id: u64) -> bool {
        match role {
            Role::Client => self.owns_paired_conn(conn_id),
            Role::Host => {
                if conn_id == 0 {
                    self.active_pair.as_ref().is_some_and(|p| p.from_standby)
                        || self.extra_pairs.values().any(|p| p.from_standby)
                } else {
                    self.active_pair
                        .as_ref()
                        .is_some_and(|p| p.conn_id == conn_id)
                        || self.extra_pairs.contains_key(&conn_id)
                        || self.host_by_conn.contains_key(&conn_id)
                }
            }
        }
    }

    fn owns_paired_conn(&self, conn_id: u64) -> bool {
        self.active_pair
            .as_ref()
            .is_some_and(|p| p.conn_id == conn_id)
            || self.extra_pairs.contains_key(&conn_id)
    }

    fn can_accept_extra_pair(&self, conn_id: u64) -> bool {
        self.active_pair.is_none()
            || self.extra_pairs.contains_key(&conn_id)
            || self.extra_pairs.len() < MAX_EXTRA_PAIRS_PER_ROOM
    }

    fn pop_non_colliding_pending_client(&mut self) -> Option<PeerHandle> {
        let pos = self
            .pending_clients
            .iter()
            .position(|c| !self.owns_paired_conn(c.conn_id))?;
        self.pending_clients.remove(pos)
    }

    fn paired_client_handle(&self, conn_id: u64) -> Option<&PeerHandle> {
        if let Some(ref p) = self.active_pair {
            if p.conn_id == conn_id {
                return Some(&p.client);
            }
        }
        self.extra_pairs.get(&conn_id).map(|p| &p.client)
    }

    fn teardown_media_for_conn(&mut self, conn_id: u64) -> Option<(Option<u64>, Option<u64>)> {
        let unlinked = self.media_pairs.remove(&conn_id).map(|(h, c)| {
            let pair_ids = (h.quic_conn_id, c.quic_conn_id);
            h.send_close(None);
            c.send_close(None);
            pair_ids
        });
        if let Some(h) = self.waiting_host_media.remove(&conn_id) {
            h.send_close(None);
        }
        if let Some(c) = self.waiting_client_media.remove(&conn_id) {
            c.send_close(None);
        }
        self.raw_media_waiters.remove(&(conn_id, Role::Host));
        self.raw_media_waiters.remove(&(conn_id, Role::Client));
        if let Some(cancel_tx) = self.raw_media_cancels.remove(&conn_id) {
            let _ = cancel_tx.send(true);
        }
        unlinked
    }

    fn control_pair_for_conn(&self, conn_id: u64) -> Option<&ControlPair> {
        if let Some(ref p) = self.active_pair {
            if p.conn_id == conn_id {
                return Some(p);
            }
        }
        self.extra_pairs.get(&conn_id)
    }

    fn mark_media_bound(&mut self, conn_id: u64) {
        if let Some(ref mut p) = self.active_pair {
            if p.conn_id == conn_id {
                p.media_ever_bound = true;
                return;
            }
        }
        if let Some(p) = self.extra_pairs.get_mut(&conn_id) {
            p.media_ever_bound = true;
        }
    }
}

/// Outcome of attempting to bind a Raw TCP (`RPT1`) Media socket into a zero-copy `hbbr`-style pipe.
pub enum RawTcpMediaBind {
    /// Second peer arrived: the first peer's waiter received `stream` + `bound_reply_wire` and will run `copy_bidirectional`.
    HandedOff,
    /// First peer arrived: wait on `peer_rx` for the matching peer's [`RawTcpMediaHandoff`], then run `copy_bidirectional`.
    Waiting {
        eff_conn_id: u64,
        peer_rx: oneshot::Receiver<RawTcpMediaHandoff>,
        cancel_rx: watch::Receiver<bool>,
    },
    /// At least one peer is on legacy WSS/QUIC; fall back to framed `RelayHub` forwarding for cross-stack interop.
    FallbackFramed,
    /// Rejected (unpaired `conn_id` or duplicate media bind).
    Rejected(RelayReply),
}

/// RAII guard unregistering a registered `peer_id` from [`RelayHub`] on any early `?` return,
/// panic, or task cancellation.
pub struct PeerRegistrationGuard {
    hub: Arc<RelayHub>,
    peer_id: u64,
}

impl PeerRegistrationGuard {
    pub fn new(hub: Arc<RelayHub>, peer_id: u64) -> Self {
        Self { hub, peer_id }
    }
}

impl Drop for PeerRegistrationGuard {
    fn drop(&mut self) {
        self.hub.unregister(self.peer_id);
    }
}

/// RAII guard holding global + per-IP connection permits on [`RelayHub`].
pub struct ConnectionPermit {
    _global: OwnedSemaphorePermit,
    ip: IpAddr,
    hub: Arc<RelayHub>,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut map = self.hub.per_ip_counts.lock().unwrap();
        if let Some(count) = map.get_mut(&self.ip) {
            if *count <= 1 {
                map.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

pub struct RegisteredPeer {
    pub peer_id: u64,
    pub initial_reply: RelayReply,
    pub rx: mpsc::Receiver<RelayOutbound>,
    pub target_slot: Arc<Mutex<RouteTarget>>,
    pub accepted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HubStats {
    pub active_rooms: usize,
    pub active_control_pairs: usize,
    pub active_media_pairs: usize,
    pub pending_clients: usize,
    pub total_registrations: u64,
    pub rejected_auth: u64,
    pub bytes_relayed: u64,
}

pub fn sanitize_screen_state(raw: &str) -> String {
    match raw.trim() {
        "active" => "active".to_string(),
        "locked" => "locked".to_string(),
        "screen_off" => "screen_off".to_string(),
        "privacy_blackout" => "privacy_blackout".to_string(),
        _ => "unknown".to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OnlineHostInfo {
    pub room_id: String,
    pub host_name: String,
    pub host_id_pub_hex: String,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub in_session: bool,
    pub active_client_name: Option<String>,
    pub online_since_ms: u64,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub screen_state: String,
    #[serde(default = "default_host_platform")]
    pub platform: String,
}

fn default_host_platform() -> String {
    "windows".to_string()
}

pub fn sanitize_host_platform(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("android") => "android".to_string(),
        _ => "windows".to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostPreviewSnapshot {
    pub room_id: String,
    pub host_id_pub_hex: String,
    pub screen_state: String,
    #[serde(default)]
    pub locked: bool,
    pub width: u16,
    pub height: u16,
    pub captured_at_ms: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_opt_arc_str"
    )]
    pub preview_b64: Option<Arc<str>>,
}

#[derive(Debug, Clone)]
pub enum DirectoryBroadcastEvent {
    HostsUpdated,
    PreviewUpdated(Arc<HostPreviewSnapshot>),
}

#[derive(Default)]
struct HubInner {
    rooms: HashMap<String, RoomState>,
    peer_room: HashMap<u64, String>,
    all_peers: HashMap<u64, PeerHandle>,
    online_hosts: HashMap<String, (u64, OnlineHostInfo)>,
    host_previews: HashMap<String, (u64, Instant, Arc<HostPreviewSnapshot>)>,
}

struct QuicConnEntry {
    conn: quinn::Connection,
    peer_tx: watch::Sender<Option<quinn::Connection>>,
}

struct NoiseConnEntry {
    tx: mpsc::Sender<Bytes>,
    rx_loss: Arc<AtomicU64>,
    peer_tx: watch::Sender<Option<NoisePeerLink>>,
}

pub struct RelayHub {
    active_token: RwLock<String>,
    token_version_tx: watch::Sender<u64>,
    kick_epoch_tx: watch::Sender<u64>,
    preview_watcher_count: AtomicUsize,
    preview_watchers: Mutex<HashMap<u64, u8>>,
    legacy_watcher_ids: Mutex<VecDeque<u64>>,
    preview_watch_tx: watch::Sender<bool>,
    preview_watch_state_tx: watch::Sender<(bool, u8)>,
    directory_events_tx: broadcast::Sender<DirectoryBroadcastEvent>,
    inner: Mutex<HubInner>,
    quic_conns: Mutex<HashMap<u64, QuicConnEntry>>,
    quic_media_peers: Mutex<HashMap<u64, u64>>,
    noise_conns: Mutex<HashMap<u64, NoiseConnEntry>>,
    noise_media_peers: Mutex<HashMap<u64, u64>>,
    global_conn_sem: Arc<Semaphore>,
    per_ip_counts: Mutex<HashMap<IpAddr, usize>>,
    max_conns_per_ip: usize,
    auth_fail_limiter: Mutex<AuthFailLimiter>,
    next_peer_id: AtomicU64,
    next_quic_id: AtomicU64,
    next_dir_id: AtomicU64,
    total_registrations: AtomicU64,
    rejected_auth: AtomicU64,
    bytes_relayed: AtomicU64,
    geo_guard: Arc<GeoAccessGuard>,
}

impl RelayHub {
    pub fn new(initial_token: String) -> Arc<Self> {
        Self::with_connection_limits(
            initial_token,
            DEFAULT_MAX_CONCURRENT_CONNS,
            DEFAULT_MAX_CONNS_PER_IP,
            DEFAULT_MAX_AUTH_FAILURES_PER_IP,
        )
    }

    pub fn with_connection_limits(
        initial_token: String,
        max_global_conns: usize,
        max_conns_per_ip: usize,
        max_auth_failures_per_ip: usize,
    ) -> Arc<Self> {
        Self::with_limits_and_geo(
            initial_token,
            max_global_conns,
            max_conns_per_ip,
            max_auth_failures_per_ip,
            Arc::new(GeoAccessGuard::default_local()),
        )
    }

    pub fn with_geo_guard(initial_token: String, geo_guard: Arc<GeoAccessGuard>) -> Arc<Self> {
        Self::with_limits_and_geo(
            initial_token,
            DEFAULT_MAX_CONCURRENT_CONNS,
            DEFAULT_MAX_CONNS_PER_IP,
            DEFAULT_MAX_AUTH_FAILURES_PER_IP,
            geo_guard,
        )
    }

    pub fn with_limits_and_geo(
        initial_token: String,
        max_global_conns: usize,
        max_conns_per_ip: usize,
        max_auth_failures_per_ip: usize,
        geo_guard: Arc<GeoAccessGuard>,
    ) -> Arc<Self> {
        let (token_version_tx, _) = watch::channel(0u64);
        let (kick_epoch_tx, _) = watch::channel(0u64);
        let (preview_watch_tx, _) = watch::channel(false);
        let (preview_watch_state_tx, _) = watch::channel((false, PREVIEW_TIER_HD));
        let (directory_events_tx, _) = broadcast::channel(DIRECTORY_EVENT_BROADCAST_CAP);
        Arc::new(Self {
            active_token: RwLock::new(initial_token),
            token_version_tx,
            kick_epoch_tx,
            preview_watcher_count: AtomicUsize::new(0),
            preview_watchers: Mutex::new(HashMap::new()),
            legacy_watcher_ids: Mutex::new(VecDeque::new()),
            preview_watch_tx,
            preview_watch_state_tx,
            directory_events_tx,
            inner: Mutex::new(HubInner::default()),
            quic_conns: Mutex::new(HashMap::new()),
            quic_media_peers: Mutex::new(HashMap::new()),
            noise_conns: Mutex::new(HashMap::new()),
            noise_media_peers: Mutex::new(HashMap::new()),
            global_conn_sem: Arc::new(Semaphore::new(max_global_conns.max(1))),
            per_ip_counts: Mutex::new(HashMap::new()),
            max_conns_per_ip: max_conns_per_ip.max(1),
            auth_fail_limiter: Mutex::new(AuthFailLimiter::new(max_auth_failures_per_ip)),
            next_peer_id: AtomicU64::new(1),
            next_quic_id: AtomicU64::new(1),
            next_dir_id: AtomicU64::new(1),
            total_registrations: AtomicU64::new(0),
            rejected_auth: AtomicU64::new(0),
            bytes_relayed: AtomicU64::new(0),
            geo_guard,
        })
    }

    pub fn geo_guard(&self) -> &Arc<GeoAccessGuard> {
        &self.geo_guard
    }

    pub fn geo_policy_status(&self) -> GeoPolicyStatus {
        self.geo_guard.status()
    }

    pub fn set_geo_policy(&self, mode: GeoPolicyMode) -> anyhow::Result<GeoPolicyStatus> {
        self.geo_guard.set_mode_and_persist(mode)
    }

    /// Attempts to acquire global + per-IP concurrency permits for `ip`, rejecting immediately if
    /// concurrency limits or per-IP auth-failure rate limits are currently exceeded.
    pub fn try_acquire_connection(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionPermit> {
        if self.is_ip_auth_rate_limited(ip) {
            return None;
        }
        let global = Arc::clone(&self.global_conn_sem).try_acquire_owned().ok()?;
        {
            let mut map = self.per_ip_counts.lock().unwrap();
            let count = map.entry(ip).or_insert(0);
            if *count >= self.max_conns_per_ip {
                if *count == 0 {
                    map.remove(&ip);
                }
                return None;
            }
            *count += 1;
        }
        Some(ConnectionPermit {
            _global: global,
            ip,
            hub: Arc::clone(self),
        })
    }

    pub fn is_ip_auth_rate_limited(&self, ip: IpAddr) -> bool {
        self.auth_fail_limiter
            .lock()
            .unwrap()
            .is_limited(ip, Instant::now())
    }

    pub fn record_rejected_auth_for_ip(&self, ip: IpAddr) {
        self.record_rejected_auth();
        self.record_ip_auth_failure(ip);
    }

    /// Records an auth failure against `ip`'s rate-limit window without double-incrementing
    /// `rejected_auth` (used after `hub.register*` already counted the rejection).
    pub fn record_ip_auth_failure(&self, ip: IpAddr) {
        self.auth_fail_limiter
            .lock()
            .unwrap()
            .record_failure(ip, Instant::now());
    }

    pub fn next_directory_id(&self) -> u64 {
        self.next_dir_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Fires whenever `set_token()` updates the active relay token (even without kicking peers).
    pub fn subscribe_token_version(&self) -> watch::Receiver<u64> {
        self.token_version_tx.subscribe()
    }

    /// Fires whenever `kick_all()` revokes active sessions.
    pub fn subscribe_kick_epoch(&self) -> watch::Receiver<u64> {
        self.kick_epoch_tx.subscribe()
    }

    /// Backward-compatible alias for [`Self::subscribe_kick_epoch`].
    pub fn subscribe_token_epoch(&self) -> watch::Receiver<u64> {
        self.kick_epoch_tx.subscribe()
    }

    pub fn subscribe_preview_watch(&self) -> watch::Receiver<bool> {
        self.preview_watch_tx.subscribe()
    }

    pub fn subscribe_preview_watch_state(&self) -> watch::Receiver<(bool, u8)> {
        self.preview_watch_state_tx.subscribe()
    }

    pub fn has_preview_watchers(&self) -> bool {
        self.preview_watcher_count.load(Ordering::Acquire) > 0
    }

    fn publish_preview_watch_state(&self, watchers: &HashMap<u64, u8>) {
        let count = watchers.len();
        let prev_count = self.preview_watcher_count.swap(count, Ordering::AcqRel);
        let active = count > 0;
        let max_tier = watchers
            .values()
            .copied()
            .max()
            .unwrap_or(PREVIEW_TIER_HD);
        let _ = self.preview_watch_tx.send_if_modified(|cur| {
            if *cur != active {
                *cur = active;
                true
            } else {
                false
            }
        });
        let next_state = (active, max_tier);
        let _ = self.preview_watch_state_tx.send_if_modified(|cur| {
            if *cur != next_state {
                *cur = next_state;
                true
            } else {
                false
            }
        });
        if prev_count > 0 && count == 0 {
            let mut inner = self.inner.lock().unwrap();
            for (_, _, snap) in inner.host_previews.values_mut() {
                if snap.preview_b64.is_some() {
                    let mut slim = (**snap).clone();
                    slim.preview_b64 = None;
                    *snap = Arc::new(slim);
                }
            }
        }
    }

    pub fn register_preview_watcher_with_quality(&self, quality: &str) -> u64 {
        let watcher_id = self.next_directory_id();
        let tier = preview_quality_to_tier(quality);
        let watchers = {
            let mut map = self.preview_watchers.lock().unwrap();
            map.insert(watcher_id, tier);
            map
        };
        self.publish_preview_watch_state(&watchers);
        watcher_id
    }

    pub fn update_preview_watcher_quality(&self, watcher_id: u64, quality: &str) {
        let tier = preview_quality_to_tier(quality);
        let watchers = {
            let mut map = self.preview_watchers.lock().unwrap();
            if let Some(slot) = map.get_mut(&watcher_id) {
                if *slot == tier {
                    return;
                }
                *slot = tier;
            } else {
                return;
            }
            map
        };
        self.publish_preview_watch_state(&watchers);
    }

    pub fn unregister_preview_watcher_by_id(&self, watcher_id: u64) {
        let watchers = {
            let mut map = self.preview_watchers.lock().unwrap();
            if map.remove(&watcher_id).is_none() {
                return;
            }
            map
        };
        self.publish_preview_watch_state(&watchers);
    }

    pub fn register_preview_watcher(&self) {
        let id = self.register_preview_watcher_with_quality("hd");
        self.legacy_watcher_ids.lock().unwrap().push_back(id);
    }

    pub fn unregister_preview_watcher(&self) {
        let id = self.legacy_watcher_ids.lock().unwrap().pop_front();
        if let Some(id) = id {
            self.unregister_preview_watcher_by_id(id);
        }
    }

    pub fn subscribe_directory_events(&self) -> broadcast::Receiver<DirectoryBroadcastEvent> {
        self.directory_events_tx.subscribe()
    }

    pub fn announce_host(&self, dir_id: u64, info: OnlineHostInfo) -> bool {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.online_hosts.contains_key(&info.room_id)
                && inner.online_hosts.len() >= MAX_ONLINE_HOSTS
            {
                return false;
            }
            let diff = match inner.online_hosts.get(&info.room_id) {
                Some((_, prev)) => {
                    prev.host_name != info.host_name
                        || prev.host_id_pub_hex != info.host_id_pub_hex
                        || prev.width != info.width
                        || prev.height != info.height
                        || prev.fps != info.fps
                        || prev.in_session != info.in_session
                        || prev.active_client_name != info.active_client_name
                        || prev.locked != info.locked
                        || prev.screen_state != info.screen_state
                        || prev.platform != info.platform
                }
                None => true,
            };
            inner
                .online_hosts
                .insert(info.room_id.clone(), (dir_id, info));
            diff
        };
        if changed {
            let _ = self
                .directory_events_tx
                .send(DirectoryBroadcastEvent::HostsUpdated);
        }
        true
    }

    pub fn remove_announced_host(&self, room_id: &str, dir_id: u64) {
        let removed = {
            let mut inner = self.inner.lock().unwrap();
            if inner
                .online_hosts
                .get(room_id)
                .is_some_and(|(owner, _)| *owner == dir_id)
            {
                inner.online_hosts.remove(room_id);
                if inner
                    .host_previews
                    .get(room_id)
                    .is_some_and(|(owner, _, _)| *owner == dir_id)
                {
                    inner.host_previews.remove(room_id);
                }
                true
            } else {
                false
            }
        };
        if removed {
            let _ = self
                .directory_events_tx
                .send(DirectoryBroadcastEvent::HostsUpdated);
        }
    }

    pub fn update_host_preview(&self, dir_id: u64, snap: HostPreviewSnapshot) -> bool {
        if snap
            .preview_b64
            .as_ref()
            .is_some_and(|b| b.len() > MAX_PREVIEW_B64_LEN)
        {
            return false;
        }
        let now = Instant::now();
        let snap_arc = Arc::new(snap);
        let (updated_host, ok) = {
            let mut inner = self.inner.lock().unwrap();
            let mut host_changed = false;
            match inner.online_hosts.get_mut(&snap_arc.room_id) {
                Some((owner, info)) if *owner == dir_id => {
                    if info.locked != snap_arc.locked || info.screen_state != snap_arc.screen_state
                    {
                        info.locked = snap_arc.locked;
                        info.screen_state = snap_arc.screen_state.clone();
                        host_changed = true;
                    }
                }
                _ => return false,
            }
            inner
                .host_previews
                .insert(snap_arc.room_id.clone(), (dir_id, now, Arc::clone(&snap_arc)));
            (host_changed, true)
        };
        if ok {
            let _ = self
                .directory_events_tx
                .send(DirectoryBroadcastEvent::PreviewUpdated(snap_arc));
            if updated_host {
                let _ = self
                    .directory_events_tx
                    .send(DirectoryBroadcastEvent::HostsUpdated);
            }
        }
        ok
    }

    pub fn list_host_previews(&self) -> Vec<Arc<HostPreviewSnapshot>> {
        let now = Instant::now();
        let idle = !self.has_preview_watchers();
        let mut inner = self.inner.lock().unwrap();
        let mut out = Vec::with_capacity(inner.host_previews.len());
        let valid_owners: HashMap<String, u64> = inner
            .online_hosts
            .iter()
            .map(|(k, (owner, _))| (k.clone(), *owner))
            .collect();
        for (room_id, (owner, updated_at, snap)) in inner.host_previews.iter_mut() {
            if valid_owners.get(room_id) != Some(owner) {
                continue;
            }
            if idle
                && snap.preview_b64.is_some()
                && now.saturating_duration_since(*updated_at) > PREVIEW_CACHE_IDLE_TTL
            {
                let mut slim = (**snap).clone();
                slim.preview_b64 = None;
                *snap = Arc::new(slim);
            }
            out.push(Arc::clone(snap));
        }
        out
    }

    pub fn list_online_hosts(&self) -> Vec<OnlineHostInfo> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<OnlineHostInfo> = inner
            .online_hosts
            .values()
            .map(|(_, info)| info.clone())
            .collect();
        out.sort_by(|a, b| {
            a.host_name
                .to_lowercase()
                .cmp(&b.host_name.to_lowercase())
                .then_with(|| a.room_id.cmp(&b.room_id))
        });
        out
    }

    pub fn token_matches(&self, provided: &str) -> bool {
        if provided.is_empty() {
            return false;
        }
        let guard = self.active_token.read().unwrap();
        if guard.is_empty() {
            return false;
        }
        bool::from(guard.as_bytes().ct_eq(provided.as_bytes()))
    }

    pub fn current_token(&self) -> String {
        self.active_token.read().unwrap().clone()
    }

    pub fn set_token(&self, new_token: String) {
        let mut guard = self.active_token.write().unwrap();
        *guard = new_token;
        self.token_version_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn record_bytes_relayed(&self, len: usize) {
        self.bytes_relayed
            .fetch_add(len as u64, Ordering::Relaxed);
    }

    pub fn take_forward_target(
        &self,
        target_slot: &Arc<Mutex<RouteTarget>>,
        bytes: &Bytes,
    ) -> Option<mpsc::Sender<RelayOutbound>> {
        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
            return None;
        }
        let mut guard = target_slot.lock().unwrap();
        match &mut *guard {
            RouteTarget::Linked(tx) => Some(tx.clone()),
            RouteTarget::BufferingHostMedia {
                frames,
                total_bytes,
            } => {
                if frames.len() < MAX_EARLY_HOST_MEDIA_FRAMES
                    && total_bytes.saturating_add(bytes.len()) <= MAX_EARLY_HOST_MEDIA_BYTES
                {
                    *total_bytes += bytes.len();
                    frames.push_back(bytes.clone());
                }
                None
            }
            RouteTarget::Unlinked => None,
        }
    }

    pub fn record_rejected_auth(&self) {
        self.rejected_auth.fetch_add(1, Ordering::Relaxed);
    }

    pub fn register_quic_connection(
        &self,
        conn: quinn::Connection,
    ) -> (u64, watch::Receiver<Option<quinn::Connection>>) {
        let id = self.next_quic_id.fetch_add(1, Ordering::Relaxed);
        let (peer_tx, peer_rx) = watch::channel(None);
        self.quic_conns
            .lock()
            .unwrap()
            .insert(id, QuicConnEntry { conn, peer_tx });
        (id, peer_rx)
    }

    pub fn unregister_quic_connection(&self, id: u64) {
        if let Some(entry) = self.quic_conns.lock().unwrap().remove(&id) {
            let _ = entry.peer_tx.send(None);
        }
        let peer_opt = self.quic_media_peers.lock().unwrap().remove(&id);
        if let Some(peer_id) = peer_opt {
            let removed_back = {
                let mut mp = self.quic_media_peers.lock().unwrap();
                if mp.get(&peer_id) == Some(&id) {
                    mp.remove(&peer_id);
                    true
                } else {
                    false
                }
            };
            if removed_back {
                if let Some(peer_entry) = self.quic_conns.lock().unwrap().get(&peer_id) {
                    let _ = peer_entry.peer_tx.send(None);
                }
            }
        }
    }

    pub fn register_noise_dgram_conn(
        &self,
        tx: mpsc::Sender<Bytes>,
    ) -> (u64, watch::Receiver<Option<NoisePeerLink>>, Arc<AtomicU64>) {
        let id = self.next_quic_id.fetch_add(1, Ordering::Relaxed);
        let rx_loss = Arc::new(AtomicU64::new(0));
        let (peer_tx, peer_rx) = watch::channel(None);
        self.noise_conns.lock().unwrap().insert(
            id,
            NoiseConnEntry {
                tx,
                rx_loss: Arc::clone(&rx_loss),
                peer_tx,
            },
        );
        (id, peer_rx, rx_loss)
    }

    pub fn unregister_noise_dgram_conn(&self, id: u64) {
        if let Some(entry) = self.noise_conns.lock().unwrap().remove(&id) {
            let _ = entry.peer_tx.send(None);
        }
        let peer_opt = self.noise_media_peers.lock().unwrap().remove(&id);
        if let Some(peer_id) = peer_opt {
            let removed_back = {
                let mut mp = self.noise_media_peers.lock().unwrap();
                if mp.get(&peer_id) == Some(&id) {
                    mp.remove(&peer_id);
                    true
                } else {
                    false
                }
            };
            if removed_back {
                if let Some(peer_entry) = self.noise_conns.lock().unwrap().get(&peer_id) {
                    let _ = peer_entry.peer_tx.send(None);
                }
            }
        }
    }

    fn link_quic_media_pair(&self, a: Option<u64>, b: Option<u64>) {
        let (Some(id_a), Some(id_b)) = (a, b) else {
            return;
        };
        if id_a == id_b {
            return;
        }
        {
            let conns = self.quic_conns.lock().unwrap();
            if let (Some(ea), Some(eb)) = (conns.get(&id_a), conns.get(&id_b)) {
                let _ = ea.peer_tx.send(Some(eb.conn.clone()));
                let _ = eb.peer_tx.send(Some(ea.conn.clone()));
                drop(conns);
                let mut mp = self.quic_media_peers.lock().unwrap();
                mp.insert(id_a, id_b);
                mp.insert(id_b, id_a);
            }
        }
        {
            let conns = self.noise_conns.lock().unwrap();
            if let (Some(ea), Some(eb)) = (conns.get(&id_a), conns.get(&id_b)) {
                let _ = ea.peer_tx.send(Some(NoisePeerLink {
                    tx: eb.tx.clone(),
                    rx_loss: Arc::clone(&eb.rx_loss),
                }));
                let _ = eb.peer_tx.send(Some(NoisePeerLink {
                    tx: ea.tx.clone(),
                    rx_loss: Arc::clone(&ea.rx_loss),
                }));
                drop(conns);
                let mut mp = self.noise_media_peers.lock().unwrap();
                mp.insert(id_a, id_b);
                mp.insert(id_b, id_a);
            }
        }
    }

    fn unlink_quic_media_pair(&self, a: Option<u64>, b: Option<u64>) {
        let mut q_ids = Vec::new();
        {
            let mut mp = self.quic_media_peers.lock().unwrap();
            for id in [a, b].into_iter().flatten() {
                if let Some(peer) = mp.remove(&id) {
                    q_ids.push(id);
                    if mp.get(&peer) == Some(&id) {
                        mp.remove(&peer);
                        q_ids.push(peer);
                    }
                }
            }
        }
        if !q_ids.is_empty() {
            let conns = self.quic_conns.lock().unwrap();
            for id in q_ids {
                if let Some(e) = conns.get(&id) {
                    let _ = e.peer_tx.send(None);
                }
            }
        }
        let mut n_ids = Vec::new();
        {
            let mut nmp = self.noise_media_peers.lock().unwrap();
            for id in [a, b].into_iter().flatten() {
                if let Some(peer) = nmp.remove(&id) {
                    n_ids.push(id);
                    if nmp.get(&peer) == Some(&id) {
                        nmp.remove(&peer);
                        n_ids.push(peer);
                    }
                }
            }
        }
        if !n_ids.is_empty() {
            let conns = self.noise_conns.lock().unwrap();
            for id in n_ids {
                if let Some(e) = conns.get(&id) {
                    let _ = e.peer_tx.send(None);
                }
            }
        }
    }

    pub fn room_has_active_pair(&self, room_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .rooms
            .get(room_id)
            .is_some_and(|r| r.active_pair.is_some() || !r.extra_pairs.is_empty())
    }

    pub fn stats(&self) -> HubStats {
        let inner = self.inner.lock().unwrap();
        let mut active_control_pairs = 0usize;
        let mut active_media_pairs = 0usize;
        let mut pending_clients = 0usize;
        for room in inner.rooms.values() {
            if room.active_pair.is_some() {
                active_control_pairs += 1;
            }
            active_control_pairs += room.extra_pairs.len();
            active_media_pairs += room.media_pairs.len();
            pending_clients += room.pending_clients.len();
        }
        HubStats {
            active_rooms: inner.rooms.len(),
            active_control_pairs,
            active_media_pairs,
            pending_clients,
            total_registrations: self.total_registrations.load(Ordering::Relaxed),
            rejected_auth: self.rejected_auth.load(Ordering::Relaxed),
            bytes_relayed: self.bytes_relayed.load(Ordering::Relaxed),
        }
    }

    /// Kicks all active peers (used by `rotate-token --kick-existing`), returning the number of peers closed.
    pub fn kick_all(&self) -> usize {
        let drained_peers: Vec<PeerHandle> = {
            let mut inner = self.inner.lock().unwrap();
            inner.rooms.clear();
            inner.peer_room.clear();
            inner.online_hosts.clear();
            inner.host_previews.clear();
            inner.all_peers.drain().map(|(_, p)| p).collect()
        };
        let _ = self
            .directory_events_tx
            .send(DirectoryBroadcastEvent::HostsUpdated);
        self.kick_epoch_tx.send_modify(|v| *v = v.wrapping_add(1));
        let count = drained_peers.len();
        for peer in drained_peers {
            peer.send_close(Some((
                RelayStatus::ReplacedByNewSession,
                "kicked due to relay_token rotation",
            )));
        }
        self.quic_media_peers.lock().unwrap().clear();
        self.noise_media_peers.lock().unwrap().clear();
        {
            let mut n = self.noise_conns.lock().unwrap();
            for (_, entry) in n.drain() {
                let _ = entry.peer_tx.send(None);
            }
        }
        let quic_list: Vec<QuicConnEntry> = {
            let mut q = self.quic_conns.lock().unwrap();
            q.drain().map(|(_, c)| c).collect()
        };
        for entry in quic_list {
            let _ = entry.peer_tx.send(None);
            entry.conn.close(0u32.into(), b"token_rotated");
        }
        count
    }

    /// Registers a peer into `RelayHub` after decoding its `"RP"` packet.
    pub fn register(&self, pkt: &RelayRegisterPacket) -> RegisteredPeer {
        self.register_with_transport(pkt, None)
    }

    /// Registers a peer into `RelayHub` with optional parent QUIC connection ID.
    pub fn register_with_transport(
        &self,
        pkt: &RelayRegisterPacket,
        quic_conn_id: Option<u64>,
    ) -> RegisteredPeer {
        if !self.token_matches(&pkt.payload.relay_token) {
            self.total_registrations.fetch_add(1, Ordering::Relaxed);
            self.rejected_auth.fetch_add(1, Ordering::Relaxed);
            let (_tx, rx) = mpsc::channel(1);
            return RegisteredPeer {
                peer_id: 0,
                initial_reply: RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: "invalid or empty relay_token".to_string(),
                },
                rx,
                target_slot: Arc::new(Mutex::new(RouteTarget::Unlinked)),
                accepted: false,
            };
        }
        self.register_authenticated(
            pkt.role,
            pkt.channel,
            &pkt.payload.room_id,
            pkt.payload.conn_id,
            quic_conn_id,
            false,
        )
    }

    /// Registers a peer whose Noise-IKpsk2 PSK `mac1` and `token_matches_noise_psk()` check have
    /// ALREADY passed (supports empty `relay_token` and derived `psk_hex` from `rp-key://v1/`).
    pub fn register_noise_udp(
        &self,
        pkt: &RelayRegisterPacket,
        noise_conn_id: Option<u64>,
    ) -> RegisteredPeer {
        self.register_authenticated(
            pkt.role,
            pkt.channel,
            &pkt.payload.room_id,
            pkt.payload.conn_id,
            noise_conn_id,
            false,
        )
    }

    /// Registers a peer whose HMAC-SHA256 challenge-response has ALREADY been verified (Raw TCP `RPT1`).
    pub fn register_raw_tcp(
        &self,
        role: Role,
        channel: Channel,
        room_id: &str,
        conn_id: u64,
    ) -> RegisteredPeer {
        self.register_authenticated(role, channel, room_id, conn_id, None, true)
    }

    fn register_authenticated(
        &self,
        role: Role,
        channel: Channel,
        room_id: &str,
        conn_id: u64,
        quic_conn_id: Option<u64>,
        is_raw_tcp: bool,
    ) -> RegisteredPeer {
        self.total_registrations.fetch_add(1, Ordering::Relaxed);
        let initial_target = if role == Role::Host && channel == Channel::Media {
            RouteTarget::BufferingHostMedia {
                frames: VecDeque::new(),
                total_bytes: 0,
            }
        } else {
            RouteTarget::Unlinked
        };
        let target_slot = Arc::new(Mutex::new(initial_target));

        let cap = match channel {
            Channel::Control => CONTROL_OUTBOUND_CAP,
            Channel::Media => MEDIA_OUTBOUND_CAP,
        };
        let (tx, rx) = mpsc::channel(cap);
        let peer_id = self.next_peer_id.fetch_add(1, Ordering::Relaxed);
        let handle = PeerHandle {
            peer_id,
            role,
            channel,
            conn_id,
            quic_conn_id,
            is_raw_tcp,
            tx,
            target_slot: Arc::clone(&target_slot),
        };

        let mut inner = self.inner.lock().unwrap();
        if !inner.rooms.contains_key(room_id) && inner.rooms.len() >= MAX_ACTIVE_ROOMS {
            self.rejected_auth.fetch_add(1, Ordering::Relaxed);
            return RegisteredPeer {
                peer_id: 0,
                initial_reply: RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: "relay active room capacity reached".to_string(),
                },
                rx,
                target_slot,
                accepted: false,
            };
        }
        let mut evicted_media_pairs: Vec<(Option<u64>, Option<u64>)> = Vec::new();
        let initial_reply = {
            let room = inner.rooms.entry(room_id.to_owned()).or_default();
            match channel {
                Channel::Control => Self::register_control(
                    room,
                    handle.clone(),
                    &self.bytes_relayed,
                    &mut evicted_media_pairs,
                ),
                Channel::Media => Self::register_media(room, handle.clone(), &self.bytes_relayed),
            }
        };

        if initial_reply.status == RelayStatus::AuthRejected {
            self.rejected_auth.fetch_add(1, Ordering::Relaxed);
            if inner
                .rooms
                .get(room_id)
                .is_some_and(RoomState::is_empty)
            {
                inner.rooms.remove(room_id);
            }
            return RegisteredPeer {
                peer_id: 0,
                initial_reply,
                rx,
                target_slot,
                accepted: false,
            };
        }

        inner.peer_room.insert(peer_id, room_id.to_owned());
        inner.all_peers.insert(peer_id, handle);
        let linked_quic_pair = if channel == Channel::Media && initial_reply.status == RelayStatus::MediaBound {
            inner.rooms.get(room_id).and_then(|room| {
                room.media_pairs.values().find_map(|(h, c)| {
                    if h.peer_id == peer_id || c.peer_id == peer_id {
                        Some((h.quic_conn_id, c.quic_conn_id))
                    } else {
                        None
                    }
                })
            })
        } else {
            None
        };
        drop(inner);
        for (a, b) in evicted_media_pairs {
            self.unlink_quic_media_pair(a, b);
        }
        if let Some((a, b)) = linked_quic_pair {
            self.link_quic_media_pair(a, b);
        }

        RegisteredPeer {
            peer_id,
            initial_reply,
            rx,
            target_slot,
            accepted: true,
        }
    }

    /// Attempts to pair an authenticated Raw TCP (`RPT1`) Media socket directly into a zero-copy
    /// `tokio::io::copy_bidirectional` pipe (`hbbr` architecture) whenever both Control peers are
    /// on Raw TCP. Returns `Ok((stream_opt, outcome))` so the caller retains `stream` when
    /// `Waiting` or `FallbackFramed`.
    pub fn try_bind_raw_tcp_media(
        &self,
        room_id: &str,
        role: Role,
        conn_id: u64,
        stream: TcpStream,
        bound_reply_wire: Vec<u8>,
        permit: Option<ConnectionPermit>,
    ) -> (Option<TcpStream>, Option<ConnectionPermit>, RawTcpMediaBind) {
        let mut inner = self.inner.lock().unwrap();
        let Some(room) = inner.rooms.get_mut(room_id) else {
            self.rejected_auth.fetch_add(1, Ordering::Relaxed);
            return (
                Some(stream),
                permit,
                RawTcpMediaBind::Rejected(RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: "unpaired conn_id for media channel".to_string(),
                }),
            );
        };
        if !room.has_control_context(role, conn_id) {
            self.rejected_auth.fetch_add(1, Ordering::Relaxed);
            return (
                Some(stream),
                permit,
                RawTcpMediaBind::Rejected(RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: "unpaired conn_id for media channel".to_string(),
                }),
            );
        }

        let eff_conn_id = match role {
            Role::Client => conn_id,
            Role::Host => {
                if conn_id != 0 {
                    conn_id
                } else {
                    let eligible = |room: &RoomState, p: &ControlPair| -> bool {
                        p.from_standby
                            && p.host.is_raw_tcp
                            && !p.media_ever_bound
                            && !room.media_pairs.contains_key(&p.conn_id)
                            && (!room.raw_media_cancels.contains_key(&p.conn_id)
                                || room.raw_media_waiters.contains_key(&(p.conn_id, Role::Client)))
                    };
                    let mut scored: Vec<(u64, u64)> = Vec::new();
                    if let Some(p) = room.active_pair.as_ref() {
                        if eligible(room, p) {
                            scored.push((p.host.peer_id, p.conn_id));
                        }
                    }
                    for p in room.extra_pairs.values() {
                        if eligible(room, p) {
                            scored.push((p.host.peer_id, p.conn_id));
                        }
                    }
                    scored.sort_by_key(|b| std::cmp::Reverse(b.0));
                    let candidates: Vec<u64> = scored.into_iter().map(|(_, cid)| cid).collect();
                    let resolved = candidates
                        .iter()
                        .copied()
                        .find(|cid| room.raw_media_waiters.contains_key(&(*cid, Role::Client)))
                        .or_else(|| candidates.first().copied());
                    match resolved {
                        Some(cid) => cid,
                        None => return (Some(stream), permit, RawTcpMediaBind::FallbackFramed),
                    }
                }
            }
        };

        let both_raw_tcp = room
            .control_pair_for_conn(eff_conn_id)
            .is_some_and(|p| p.host.is_raw_tcp && p.client.is_raw_tcp);
        if !both_raw_tcp {
            return (Some(stream), permit, RawTcpMediaBind::FallbackFramed);
        }

        let other_role = match role {
            Role::Host => Role::Client,
            Role::Client => Role::Host,
        };

        if let Some(waiter_tx) = room.raw_media_waiters.remove(&(eff_conn_id, other_role)) {
            self.total_registrations.fetch_add(1, Ordering::Relaxed);
            room.mark_media_bound(eff_conn_id);
            match waiter_tx.send(RawTcpMediaHandoff {
                stream,
                bound_reply_wire,
                permit,
            }) {
                Ok(()) => return (None, None, RawTcpMediaBind::HandedOff),
                Err(returned) => {
                    room.raw_media_cancels.remove(&eff_conn_id);
                    let (tx, peer_rx) = oneshot::channel();
                    let (cancel_tx, cancel_rx) = watch::channel(false);
                    room.raw_media_waiters.insert((eff_conn_id, role), tx);
                    room.raw_media_cancels.insert(eff_conn_id, cancel_tx);
                    return (
                        Some(returned.stream),
                        returned.permit,
                        RawTcpMediaBind::Waiting {
                            eff_conn_id,
                            peer_rx,
                            cancel_rx,
                        },
                    );
                }
            }
        }

        if room.raw_media_waiters.contains_key(&(eff_conn_id, role))
            || room.raw_media_cancels.contains_key(&eff_conn_id)
        {
            self.rejected_auth.fetch_add(1, Ordering::Relaxed);
            return (
                Some(stream),
                permit,
                RawTcpMediaBind::Rejected(RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: "media channel already bound for conn_id".to_string(),
                }),
            );
        }

        self.total_registrations.fetch_add(1, Ordering::Relaxed);
        if role == Role::Host {
            room.mark_media_bound(eff_conn_id);
        }
        let (tx, peer_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        room.raw_media_waiters.insert((eff_conn_id, role), tx);
        room.raw_media_cancels.insert(eff_conn_id, cancel_tx);
        (
            Some(stream),
            permit,
            RawTcpMediaBind::Waiting {
                eff_conn_id,
                peer_rx,
                cancel_rx,
            },
        )
    }

    pub fn cleanup_raw_tcp_media(&self, room_id: &str, eff_conn_id: u64, role: Role) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(room) = inner.rooms.get_mut(room_id) {
            room.raw_media_waiters.remove(&(eff_conn_id, role));
            if let Some(cancel_tx) = room.raw_media_cancels.remove(&eff_conn_id) {
                let _ = cancel_tx.send(true);
            }
            if room.is_empty() {
                inner.rooms.remove(room_id);
            }
        }
    }

    fn register_control(
        room: &mut RoomState,
        handle: PeerHandle,
        bytes_relayed: &AtomicU64,
        evicted_media_pairs: &mut Vec<(Option<u64>, Option<u64>)>,
    ) -> RelayReply {
        match handle.role {
            Role::Host => {
                if handle.conn_id == 0 {
                    if room.active_pair.is_none() || room.extra_pairs.len() < MAX_EXTRA_PAIRS_PER_ROOM
                    {
                        if let Some(client) = room.pop_non_colliding_pending_client() {
                            handle.link_with(&client, bytes_relayed);
                            let conn_id = client.conn_id;
                            let no_dgram = is_cross_transport_no_dgram(&handle, &client);
                            client.send_peer_paired_notice(conn_id, no_dgram);
                            let pair = ControlPair {
                                host: handle,
                                client,
                                conn_id,
                                from_standby: true,
                                media_ever_bound: false,
                            };
                            let host_is_dgram = pair.host.quic_conn_id.is_some();
                            if room.active_pair.is_none() {
                                room.active_pair = Some(pair);
                            } else {
                                room.extra_pairs.insert(conn_id, pair);
                            }
                            let mut reply = RelayReply::with_peer_conn_id(
                                RelayStatus::PeerPaired,
                                "peer paired",
                                conn_id,
                            );
                            if no_dgram && host_is_dgram {
                                append_no_dgram_tag(&mut reply.reason);
                            }
                            return reply;
                        }
                    }
                    if let Some(old) = room.host_standby.replace(handle) {
                        old.send_close(Some((
                            RelayStatus::ReplacedByNewSession,
                            "replaced by newer host standby",
                        )));
                    }
                    RelayReply {
                        status: RelayStatus::RegisteredWaiting,
                        reason: "host standby registered".to_string(),
                    }
                } else {
                    if room
                        .active_pair
                        .as_ref()
                        .is_none_or(|p| p.conn_id != handle.conn_id)
                    {
                        if let Some(pos) = room
                            .pending_clients
                            .iter()
                            .position(|c| c.conn_id == handle.conn_id)
                        {
                            if !room.can_accept_extra_pair(handle.conn_id) {
                                return RelayReply {
                                    status: RelayStatus::AuthRejected,
                                    reason: "room extra session pairs capacity reached".to_string(),
                                };
                            }
                            let client = room.pending_clients.remove(pos).expect("position valid");
                            handle.link_with(&client, bytes_relayed);
                            let conn_id = handle.conn_id;
                            let no_dgram = is_cross_transport_no_dgram(&handle, &client);
                            client.send_peer_paired_notice(conn_id, no_dgram);
                            let pair = ControlPair {
                                host: handle,
                                client,
                                conn_id,
                                from_standby: false,
                                media_ever_bound: false,
                            };
                            let host_is_dgram = pair.host.quic_conn_id.is_some();
                            if room.active_pair.is_none() {
                                room.active_pair = Some(pair);
                            } else {
                                if let Some(old_pair) = room.extra_pairs.remove(&conn_id) {
                                    if let Some(ids) = room.teardown_media_for_conn(conn_id) {
                                        evicted_media_pairs.push(ids);
                                    }
                                    old_pair.host.send_close(Some((
                                        RelayStatus::ReplacedByNewSession,
                                        "replaced by new session",
                                    )));
                                    old_pair.client.send_close(Some((
                                        RelayStatus::ReplacedByNewSession,
                                        "replaced by new session",
                                    )));
                                }
                                room.extra_pairs.insert(conn_id, pair);
                            }
                            let mut reply = RelayReply::with_peer_conn_id(
                                RelayStatus::PeerPaired,
                                "peer paired",
                                conn_id,
                            );
                            if no_dgram && host_is_dgram {
                                append_no_dgram_tag(&mut reply.reason);
                            }
                            return reply;
                        }
                    }
                    if !room.host_by_conn.contains_key(&handle.conn_id)
                        && room.host_by_conn.len() >= MAX_EXTRA_PAIRS_PER_ROOM
                    {
                        return RelayReply {
                            status: RelayStatus::AuthRejected,
                            reason: "room extra session pairs capacity reached".to_string(),
                        };
                    }
                    if let Some(old) = room.host_by_conn.insert(handle.conn_id, handle) {
                        old.send_close(Some((
                            RelayStatus::ReplacedByNewSession,
                            "replaced by newer host control",
                        )));
                    }
                    RelayReply {
                        status: RelayStatus::RegisteredWaiting,
                        reason: "host control registered".to_string(),
                    }
                }
            }
            Role::Client => {
                if !room
                    .active_pair
                    .as_ref()
                    .is_some_and(|p| p.conn_id == handle.conn_id)
                    && room.host_by_conn.contains_key(&handle.conn_id)
                {
                    if !room.can_accept_extra_pair(handle.conn_id) {
                        return RelayReply {
                            status: RelayStatus::AuthRejected,
                            reason: "room extra session pairs capacity reached".to_string(),
                        };
                    }
                    if let Some(host) = room.host_by_conn.remove(&handle.conn_id) {
                        handle.link_with(&host, bytes_relayed);
                        let conn_id = handle.conn_id;
                        let no_dgram = is_cross_transport_no_dgram(&handle, &host);
                        host.send_peer_paired_notice(conn_id, no_dgram);
                        let pair = ControlPair {
                            host,
                            client: handle,
                            conn_id,
                            from_standby: false,
                            media_ever_bound: false,
                        };
                        let client_is_dgram = pair.client.quic_conn_id.is_some();
                        if room.active_pair.is_none() {
                            room.active_pair = Some(pair);
                        } else {
                            if let Some(old_pair) = room.extra_pairs.remove(&conn_id) {
                                if let Some(ids) = room.teardown_media_for_conn(conn_id) {
                                    evicted_media_pairs.push(ids);
                                }
                                old_pair.host.send_close(Some((
                                    RelayStatus::ReplacedByNewSession,
                                    "replaced by new session",
                                )));
                                old_pair.client.send_close(Some((
                                    RelayStatus::ReplacedByNewSession,
                                    "replaced by new session",
                                )));
                            }
                            room.extra_pairs.insert(conn_id, pair);
                        }
                        let mut reply = RelayReply {
                            status: RelayStatus::PeerPaired,
                            reason: "peer paired".to_string(),
                        };
                        if no_dgram && client_is_dgram {
                            append_no_dgram_tag(&mut reply.reason);
                        }
                        return reply;
                    }
                }

                // T4-09 Live Standby Pairing: even if `active_pair` is occupied, pair an incoming
                // non-colliding Client with `host_standby` into `extra_pairs` so Host can run
                // `AuthHello -> AuthConfirm` without interrupting `Client1` in `active_pair`.
                if !room.owns_paired_conn(handle.conn_id) && room.host_standby.is_some() {
                    if !room.can_accept_extra_pair(handle.conn_id) {
                        return RelayReply {
                            status: RelayStatus::AuthRejected,
                            reason: "room extra session pairs capacity reached".to_string(),
                        };
                    }
                    if let Some(host) = room.host_standby.take() {
                        handle.link_with(&host, bytes_relayed);
                        let conn_id = handle.conn_id;
                        let no_dgram = is_cross_transport_no_dgram(&handle, &host);
                        host.send_peer_paired_notice(conn_id, no_dgram);
                        let pair = ControlPair {
                            host,
                            client: handle,
                            conn_id,
                            from_standby: true,
                            media_ever_bound: false,
                        };
                        let client_is_dgram = pair.client.quic_conn_id.is_some();
                        if room.active_pair.is_none() {
                            room.active_pair = Some(pair);
                        } else {
                            room.extra_pairs.insert(conn_id, pair);
                        }
                        let mut reply = RelayReply {
                            status: RelayStatus::PeerPaired,
                            reason: "peer paired".to_string(),
                        };
                        if no_dgram && client_is_dgram {
                            append_no_dgram_tag(&mut reply.reason);
                        }
                        return reply;
                    }
                }

                // Safe Exclusive Session: never drop an active pair for an incoming client.
                if let Some(pos) = room
                    .pending_clients
                    .iter()
                    .position(|c| c.conn_id == handle.conn_id)
                {
                    if let Some(old_pending) = room.pending_clients.remove(pos) {
                        old_pending.send_close(Some((
                            RelayStatus::ReplacedByNewSession,
                            "replaced pending client",
                        )));
                    }
                } else if room.pending_clients.len() >= MAX_PENDING_CLIENTS_PER_ROOM {
                    return RelayReply {
                        status: RelayStatus::AuthRejected,
                        reason: "room pending client queue full".to_string(),
                    };
                }
                room.pending_clients.push_back(handle);
                RelayReply {
                    status: RelayStatus::RegisteredWaiting,
                    reason: "waiting for host session".to_string(),
                }
            }
        }
    }

    fn register_media(
        room: &mut RoomState,
        handle: PeerHandle,
        bytes_relayed: &AtomicU64,
    ) -> RelayReply {
        if !room.has_control_context(handle.role, handle.conn_id) {
            return RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "unpaired conn_id for media channel".to_string(),
            };
        }

        match handle.role {
            Role::Client => {
                let Some(paired_client) = room.paired_client_handle(handle.conn_id) else {
                    return RelayReply {
                        status: RelayStatus::AuthRejected,
                        reason: "unpaired conn_id for media channel".to_string(),
                    };
                };
                // On QUIC, `paired_client.quic_conn_id != handle.quic_conn_id` binds Media strictly
                // to the same QUIC connection (and blocks cross-transport WSS <-> QUIC Client Media
                // hijacking). On WSS (`quic_conn_id == None`), `RelayRegisterPayload` only carries
                // `conn_id: u64` without a separate WSS media secret, so security against WSS
                // `Media` racing relies on high-entropy random 64-bit `conn_id`s inside TLS +
                // E2EE `k_h2c_media`. We intentionally do NOT reject WSS `Media` when an unrelated
                // `pending_clients` entry shares `conn_id`, as that would let a pending attacker
                // DoS the legitimate paired WSS client.
                if paired_client.quic_conn_id != handle.quic_conn_id {
                    return RelayReply {
                        status: RelayStatus::AuthRejected,
                        reason: "media channel transport connection mismatch".to_string(),
                    };
                }
                if room.waiting_client_media.contains_key(&handle.conn_id)
                    || room.media_pairs.contains_key(&handle.conn_id)
                {
                    return RelayReply {
                        status: RelayStatus::AuthRejected,
                        reason: "media channel already bound for client conn_id".to_string(),
                    };
                }
                if let Some(host_m) = room.waiting_host_media.remove(&handle.conn_id) {
                    let cid = handle.conn_id;
                    let no_dgram = is_cross_transport_no_dgram(&handle, &host_m);
                    let client_is_dgram = handle.quic_conn_id.is_some();
                    handle.link_with(&host_m, bytes_relayed);
                    room.media_pairs.insert(cid, (host_m, handle));
                    room.mark_media_bound(cid);
                    let mut reply = RelayReply {
                        status: RelayStatus::MediaBound,
                        reason: "media bound".to_string(),
                    };
                    if no_dgram && client_is_dgram {
                        append_no_dgram_tag(&mut reply.reason);
                    }
                    reply
                } else {
                    let cid = handle.conn_id;
                    room.waiting_client_media.insert(cid, handle);
                    RelayReply {
                        status: RelayStatus::RegisteredWaiting,
                        reason: "media registered waiting".to_string(),
                    }
                }
            }
            Role::Host => {
                let eff_conn_id = if handle.conn_id != 0 {
                    if room.waiting_host_media.contains_key(&handle.conn_id)
                        || room.media_pairs.contains_key(&handle.conn_id)
                    {
                        return RelayReply {
                            status: RelayStatus::AuthRejected,
                            reason: "media channel already bound for host conn_id".to_string(),
                        };
                    }
                    handle.conn_id
                } else {
                    // Legacy fallback when standby Host sends `conn_id == 0`: exclude pairs that
                    // previously had media bound (`media_ever_bound`) and prefer newer pairs
                    // (descending `host.peer_id`) so replacement media never mis-binds onto a
                    // closing old session.
                    let eligible = |room: &RoomState, p: &ControlPair| -> bool {
                        p.from_standby
                            && !p.media_ever_bound
                            && p.host.quic_conn_id == handle.quic_conn_id
                            && !room.media_pairs.contains_key(&p.conn_id)
                            && !room.waiting_host_media.contains_key(&p.conn_id)
                    };
                    let mut scored: Vec<(u64, u64)> = Vec::new();
                    if let Some(p) = room.active_pair.as_ref() {
                        if eligible(room, p) {
                            scored.push((p.host.peer_id, p.conn_id));
                        }
                    }
                    for p in room.extra_pairs.values() {
                        if eligible(room, p) {
                            scored.push((p.host.peer_id, p.conn_id));
                        }
                    }
                    scored.sort_by_key(|b| std::cmp::Reverse(b.0));
                    let candidates: Vec<u64> = scored.into_iter().map(|(_, cid)| cid).collect();

                    let resolved = candidates
                        .iter()
                        .copied()
                        .find(|cid| room.waiting_client_media.contains_key(cid))
                        .or_else(|| candidates.first().copied());

                    let Some(cid) = resolved else {
                        return RelayReply {
                            status: RelayStatus::AuthRejected,
                            reason: "media channel already bound for host conn_id".to_string(),
                        };
                    };
                    cid
                };

                if let Some(client_m) = room.waiting_client_media.remove(&eff_conn_id) {
                    let no_dgram = is_cross_transport_no_dgram(&handle, &client_m);
                    let host_is_dgram = handle.quic_conn_id.is_some();
                    handle.link_with(&client_m, bytes_relayed);
                    room.media_pairs.insert(eff_conn_id, (handle, client_m));
                    room.mark_media_bound(eff_conn_id);
                    let mut reply = RelayReply {
                        status: RelayStatus::MediaBound,
                        reason: "media bound".to_string(),
                    };
                    if no_dgram && host_is_dgram {
                        append_no_dgram_tag(&mut reply.reason);
                    }
                    reply
                } else {
                    room.waiting_host_media.insert(eff_conn_id, handle);
                    room.mark_media_bound(eff_conn_id);
                    RelayReply {
                        status: RelayStatus::RegisteredWaiting,
                        reason: "media registered waiting".to_string(),
                    }
                }
            }
        }
    }

    fn handle_paired_client_disconnect(
        room: &mut RoomState,
        pair: ControlPair,
        bytes_relayed: &AtomicU64,
    ) {
        pair.host.unlink();
        if pair.from_standby {
            if let Some(next_client) = room.pop_non_colliding_pending_client() {
                let next_conn_id = next_client.conn_id;
                if let Some(fresh_host) = room.host_standby.take() {
                    // Prefer a fresh standby Host socket instead of reusing the closing pair.host.
                    pair.host.send_close(Some((
                        RelayStatus::PeerDisconnected,
                        "client disconnected",
                    )));
                    fresh_host.link_with(&next_client, bytes_relayed);
                    let no_dgram = is_cross_transport_no_dgram(&fresh_host, &next_client);
                    fresh_host.send_peer_paired_notice(next_conn_id, no_dgram);
                    next_client.send_peer_paired_notice(next_conn_id, no_dgram);
                    let new_pair = ControlPair {
                        host: fresh_host,
                        client: next_client,
                        conn_id: next_conn_id,
                        from_standby: true,
                        media_ever_bound: false,
                    };
                    if room.active_pair.is_none() {
                        room.active_pair = Some(new_pair);
                    } else {
                        room.extra_pairs.insert(next_conn_id, new_pair);
                    }
                } else {
                    pair.host
                        .send_notice(RelayStatus::PeerDisconnected, "client disconnected");
                    pair.host.link_with(&next_client, bytes_relayed);
                    let no_dgram = is_cross_transport_no_dgram(&pair.host, &next_client);
                    pair.host.send_peer_paired_notice(next_conn_id, no_dgram);
                    next_client.send_peer_paired_notice(next_conn_id, no_dgram);
                    let new_pair = ControlPair {
                        host: pair.host,
                        client: next_client,
                        conn_id: next_conn_id,
                        from_standby: true,
                        media_ever_bound: false,
                    };
                    if room.active_pair.is_none() {
                        room.active_pair = Some(new_pair);
                    } else {
                        room.extra_pairs.insert(next_conn_id, new_pair);
                    }
                }
            } else {
                // Never recycle a previously paired standby Host socket back into
                // `room.host_standby` once `PeerDisconnected` is sent: real hosts close
                // `pair.host` on `PeerDisconnected` and open a fresh `conn_id = 0` standby,
                // so re-inserting `pair.host` creates a zombie standby race under
                // asymmetric link delays.
                pair.host.send_close(Some((
                    RelayStatus::PeerDisconnected,
                    "client disconnected",
                )));
            }
        } else {
            pair.host
                .send_notice(RelayStatus::PeerDisconnected, "client disconnected");
            if let Some(pos) = room
                .pending_clients
                .iter()
                .position(|c| c.conn_id == pair.conn_id)
            {
                let next_client = room.pending_clients.remove(pos).unwrap();
                pair.host.link_with(&next_client, bytes_relayed);
                let no_dgram = is_cross_transport_no_dgram(&pair.host, &next_client);
                pair.host.send_peer_paired_notice(pair.conn_id, no_dgram);
                next_client.send_peer_paired_notice(pair.conn_id, no_dgram);
                let new_pair = ControlPair {
                    host: pair.host,
                    client: next_client,
                    conn_id: pair.conn_id,
                    from_standby: false,
                    media_ever_bound: false,
                };
                if room.active_pair.is_none() {
                    room.active_pair = Some(new_pair);
                } else {
                    room.extra_pairs.insert(pair.conn_id, new_pair);
                }
            } else if let Some(old) = room.host_by_conn.insert(pair.conn_id, pair.host) {
                old.send_close(Some((
                    RelayStatus::ReplacedByNewSession,
                    "replaced by newer host control",
                )));
            }
        }
    }

    /// Unregisters a disconnected peer, notifying its counterpart and promoting any queued client.
    pub fn unregister(&self, peer_id: u64) {
        if peer_id == 0 {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let Some(handle) = inner.all_peers.remove(&peer_id) else {
            return;
        };
        handle.unlink();
        let Some(room_id) = inner.peer_room.remove(&peer_id) else {
            return;
        };
        let Some(room) = inner.rooms.get_mut(&room_id) else {
            return;
        };
        let mut unlinked_quic_pair: Option<(Option<u64>, Option<u64>)> = None;

        match handle.channel {
            Channel::Control => {
                if room
                    .host_standby
                    .as_ref()
                    .is_some_and(|h| h.peer_id == peer_id)
                {
                    room.host_standby = None;
                } else if room
                    .host_by_conn
                    .get(&handle.conn_id)
                    .is_some_and(|h| h.peer_id == peer_id)
                {
                    room.host_by_conn.remove(&handle.conn_id);
                    unlinked_quic_pair = room.teardown_media_for_conn(handle.conn_id);
                } else if let Some(pos) = room
                    .pending_clients
                    .iter()
                    .position(|c| c.peer_id == peer_id)
                {
                    room.pending_clients.remove(pos);
                    if !room.owns_paired_conn(handle.conn_id) {
                        if let Some(c) = room.waiting_client_media.remove(&handle.conn_id) {
                            c.send_close(None);
                        }
                    }
                } else if room
                    .active_pair
                    .as_ref()
                    .is_some_and(|p| p.host.peer_id == peer_id || p.client.peer_id == peer_id)
                {
                    let pair = room.active_pair.take().unwrap();
                    unlinked_quic_pair = room.teardown_media_for_conn(pair.conn_id);
                    if pair.host.peer_id == peer_id {
                        // Host dropped: close active client with ReplacedByNewSession if another pair is already active, else PeerDisconnected.
                        if !room.extra_pairs.is_empty() {
                            pair.client.send_close(Some((
                                RelayStatus::ReplacedByNewSession,
                                "session replaced by newer host session",
                            )));
                            if let Some(next_cid) = room.extra_pairs.keys().min().copied() {
                                if let Some(promoted) = room.extra_pairs.remove(&next_cid) {
                                    room.active_pair = Some(promoted);
                                }
                            }
                        } else {
                            pair.client.send_close(Some((
                                RelayStatus::PeerDisconnected,
                                "host disconnected",
                            )));
                        }
                    } else {
                        Self::handle_paired_client_disconnect(room, pair, &self.bytes_relayed);
                    }
                } else {
                    let matched_conn = room.extra_pairs.iter().find_map(|(&cid, p)| {
                        if p.host.peer_id == peer_id || p.client.peer_id == peer_id {
                            Some(cid)
                        } else {
                            None
                        }
                    });
                    if let Some(cid) = matched_conn {
                        let pair = room.extra_pairs.remove(&cid).unwrap();
                        unlinked_quic_pair = room.teardown_media_for_conn(cid);
                        if pair.host.peer_id == peer_id {
                            pair.client.send_close(Some((
                                RelayStatus::PeerDisconnected,
                                "host disconnected",
                            )));
                        } else {
                            Self::handle_paired_client_disconnect(room, pair, &self.bytes_relayed);
                        }
                    }
                }
            }
            Channel::Media => {
                let matched_waiting_host = room.waiting_host_media.iter().find_map(|(&cid, h)| {
                    if h.peer_id == peer_id {
                        Some(cid)
                    } else {
                        None
                    }
                });
                if let Some(cid) = matched_waiting_host {
                    room.waiting_host_media.remove(&cid);
                } else if room
                    .waiting_client_media
                    .get(&handle.conn_id)
                    .is_some_and(|c| c.peer_id == peer_id)
                {
                    room.waiting_client_media.remove(&handle.conn_id);
                } else {
                    let matched = room.media_pairs.iter().find_map(|(&cid, (h, c))| {
                        if h.peer_id == peer_id || c.peer_id == peer_id {
                            Some(cid)
                        } else {
                            None
                        }
                    });
                    if let Some(cid) = matched {
                        let (h, c) = room.media_pairs.remove(&cid).unwrap();
                        unlinked_quic_pair = Some((h.quic_conn_id, c.quic_conn_id));
                        if h.peer_id == peer_id {
                            c.send_close(None);
                        } else {
                            h.send_close(None);
                        }
                    }
                }
            }
        }

        if room.is_empty() {
            inner.rooms.remove(&room_id);
        }
        drop(inner);
        if let Some((a, b)) = unlinked_quic_pair {
            self.unlink_quic_media_pair(a, b);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use core_proto::RelayRegisterPayload;

    fn reg_pkt(role: Role, channel: Channel, room: &str, token: &str, conn_id: u64) -> RelayRegisterPacket {
        RelayRegisterPacket {
            role,
            channel,
            payload: RelayRegisterPayload {
                room_id: room.to_string(),
                relay_token: token.to_string(),
                conn_id,
            },
        }
    }

    #[test]
    fn token_constant_time_and_empty_rejection() {
        let hub = RelayHub::new("secret-abc".to_string());
        let bad_empty = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "", 1));
        assert!(!bad_empty.accepted);
        assert_eq!(bad_empty.initial_reply.status, RelayStatus::AuthRejected);

        let bad_wrong = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "secret-ab", 1));
        assert!(!bad_wrong.accepted);
        assert_eq!(bad_wrong.initial_reply.status, RelayStatus::AuthRejected);

        let ok = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "secret-abc", 0));
        assert!(ok.accepted);
        assert_eq!(ok.initial_reply.status, RelayStatus::RegisteredWaiting);
    }

    #[test]
    fn extra_pairs_and_host_replacement_notice() {
        let hub = RelayHub::new("tok".to_string());
        let mut h1 = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 0));
        let c1 = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 1));
        assert_eq!(c1.initial_reply.status, RelayStatus::PeerPaired);
        let mut c1_rx = c1.rx;
        assert!(matches!(h1.rx.try_recv(), Ok(RelayOutbound::NoticeReply(r)) if r.status == RelayStatus::PeerPaired));

        // Host opens a parallel Control slot for conn_id=2 and pairs Client #2 without dropping Client #1
        let mut h2 = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 2));
        assert_eq!(h2.initial_reply.status, RelayStatus::RegisteredWaiting);
        let c2 = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 2));
        assert_eq!(c2.initial_reply.status, RelayStatus::PeerPaired);
        assert!(matches!(h2.rx.try_recv(), Ok(RelayOutbound::NoticeReply(r)) if r.status == RelayStatus::PeerPaired));

        // Client #1 is still alive; Host drops h1 to replace Client #1 -> Client #1 gets ReplacedByNewSession
        hub.unregister(h1.peer_id);
        match c1_rx.try_recv() {
            Ok(RelayOutbound::Close(Some(rr))) => {
                assert_eq!(rr.status, RelayStatus::ReplacedByNewSession);
            }
            other => panic!("expected ReplacedByNewSession close, got {other:?}"),
        }
    }

    #[test]
    fn media_standby_fallback_and_duplicate_rejection() {
        let hub = RelayHub::new("tok".to_string());
        let _h = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 0));
        let _c = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 42));

        // Host opens Media with standby conn_id=0
        let hm = hub.register(&reg_pkt(Role::Host, Channel::Media, "r1", "tok", 0));
        assert!(hm.accepted);
        assert_eq!(hm.initial_reply.status, RelayStatus::RegisteredWaiting);

        // Duplicate Host Media rejected
        let hm_dup = hub.register(&reg_pkt(Role::Host, Channel::Media, "r1", "tok", 0));
        assert!(!hm_dup.accepted);
        assert_eq!(hm_dup.initial_reply.status, RelayStatus::AuthRejected);

        // Client opens Media with conn_id=42 -> matches Host standby Media!
        let cm = hub.register(&reg_pkt(Role::Client, Channel::Media, "r1", "tok", 42));
        assert!(cm.accepted);
        assert_eq!(cm.initial_reply.status, RelayStatus::MediaBound);
    }

    #[test]
    fn pending_client_queue_bounded_and_kick_all() {
        let hub = RelayHub::new("tok".to_string());
        let _h = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 0));
        let _c1 = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 1));

        for cid in 2..=(MAX_PENDING_CLIENTS_PER_ROOM as u64 + 1) {
            let p = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", cid));
            assert!(p.accepted);
            assert_eq!(p.initial_reply.status, RelayStatus::RegisteredWaiting);
        }

        // Next distinct client exceeds queue cap -> rejected cleanly without hurting active pair
        let overflow = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 999));
        assert!(!overflow.accepted);
        assert_eq!(overflow.initial_reply.status, RelayStatus::AuthRejected);

        let kicked = hub.kick_all();
        assert!(kicked >= 2);
        assert_eq!(hub.stats().active_rooms, 0);
    }

    #[test]
    fn standby_client_disconnect_without_media_evicts_waiting_host_media() {
        let hub = RelayHub::new("tok".to_string());
        let h1 = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 0));
        let c1 = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 101));
        assert_eq!(c1.initial_reply.status, RelayStatus::PeerPaired);

        // Host opens standby Media(0) while Client1 has NOT opened Media yet.
        let mut h1_media = hub.register(&reg_pkt(Role::Host, Channel::Media, "r1", "tok", 0));
        assert!(h1_media.accepted);
        assert_eq!(h1_media.initial_reply.status, RelayStatus::RegisteredWaiting);

        // Fresh standby Host h2 registers before c1 disconnects.
        let mut h2 = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 0));
        assert_eq!(h2.initial_reply.status, RelayStatus::RegisteredWaiting);

        // Client1 disconnects BEFORE opening Media (and BEFORE h1_media's socket finishes closing!).
        hub.unregister(c1.peer_id);
        assert!(matches!(
            h1_media.rx.try_recv(),
            Ok(RelayOutbound::Close(None))
        ));

        // Client2 immediately connects Control(102) -> pairs with h2.
        let c2 = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 102));
        assert_eq!(c2.initial_reply.status, RelayStatus::PeerPaired);
        assert!(matches!(
            h2.rx.try_recv(),
            Ok(RelayOutbound::NoticeReply(r)) if r.status == RelayStatus::PeerPaired
        ));

        // h2 opens Media(0) BEFORE h1_media.peer_id unregisters -> MUST succeed (no aliasing!).
        let h2_media = hub.register(&reg_pkt(Role::Host, Channel::Media, "r1", "tok", 0));
        assert!(h2_media.accepted);
        assert_eq!(h2_media.initial_reply.status, RelayStatus::RegisteredWaiting);

        // Late unregister of evicted h1_media and h1 MUST NOT disturb h2_media!
        hub.unregister(h1_media.peer_id);
        hub.unregister(h1.peer_id);

        let c2_media = hub.register(&reg_pkt(Role::Client, Channel::Media, "r1", "tok", 102));
        assert!(c2_media.accepted);
        assert_eq!(c2_media.initial_reply.status, RelayStatus::MediaBound);
        assert_eq!(hub.stats().rejected_auth, 0);
    }

    #[test]
    fn early_host_media_frames_buffered_fifo_until_client_binds() {
        let hub = RelayHub::new("tok".to_string());
        let _h = hub.register(&reg_pkt(Role::Host, Channel::Control, "r1", "tok", 0));
        let _c = hub.register(&reg_pkt(Role::Client, Channel::Control, "r1", "tok", 77));

        let hm = hub.register(&reg_pkt(Role::Host, Channel::Media, "r1", "tok", 0));
        assert!(hm.accepted);
        assert_eq!(hm.initial_reply.status, RelayStatus::RegisteredWaiting);

        let f0 = Bytes::from_static(b"video-config-nonce-0");
        let f1 = Bytes::from_static(b"idr-frame-nonce-1");
        assert!(hub.take_forward_target(&hm.target_slot, &f0).is_none());
        assert!(hub.take_forward_target(&hm.target_slot, &f1).is_none());
        assert_eq!(hub.stats().bytes_relayed, 0);

        let mut cm = hub.register(&reg_pkt(Role::Client, Channel::Media, "r1", "tok", 77));
        assert!(cm.accepted);
        assert_eq!(cm.initial_reply.status, RelayStatus::MediaBound);
        assert_eq!(
            hub.stats().bytes_relayed,
            (f0.len() + f1.len()) as u64
        );
        assert!(matches!(cm.rx.try_recv(), Ok(RelayOutbound::Data(b)) if b == f0));
        assert!(matches!(cm.rx.try_recv(), Ok(RelayOutbound::Data(b)) if b == f1));
        assert!(hub.take_forward_target(&hm.target_slot, &Bytes::from_static(b"p")).is_some());
    }

    #[test]
    fn connection_permit_drop_prunes_per_ip_counts_map() {
        let hub = RelayHub::with_connection_limits("tok".to_string(), 64, 4, 10);
        let ip1: IpAddr = "198.51.100.1".parse().unwrap();
        let ip2: IpAddr = "198.51.100.2".parse().unwrap();

        let p1 = hub.try_acquire_connection(ip1).unwrap();
        let p2a = hub.try_acquire_connection(ip2).unwrap();
        let p2b = hub.try_acquire_connection(ip2).unwrap();
        assert_eq!(hub.per_ip_counts.lock().unwrap().len(), 2);

        drop(p1);
        {
            let map = hub.per_ip_counts.lock().unwrap();
            assert_eq!(map.len(), 1);
            assert!(!map.contains_key(&ip1));
            assert!(map.contains_key(&ip2));
        }

        drop(p2a);
        assert_eq!(hub.per_ip_counts.lock().unwrap().len(), 1);

        drop(p2b);
        assert!(hub.per_ip_counts.lock().unwrap().is_empty());
    }

    #[test]
    fn early_host_media_32_frames_delivered_without_drop_and_extra_pairs_capped() {
        let hub = RelayHub::new("tok".to_string());
        let _h = hub.register(&reg_pkt(Role::Host, Channel::Control, "r-cap", "tok", 0));
        let _c = hub.register(&reg_pkt(Role::Client, Channel::Control, "r-cap", "tok", 1));
        let hm = hub.register(&reg_pkt(Role::Host, Channel::Media, "r-cap", "tok", 0));
        assert!(hm.accepted);

        for i in 0..MAX_EARLY_HOST_MEDIA_FRAMES {
            let payload = Bytes::from(vec![i as u8; 16]);
            assert!(hub.take_forward_target(&hm.target_slot, &payload).is_none());
        }

        let mut cm = hub.register(&reg_pkt(Role::Client, Channel::Media, "r-cap", "tok", 1));
        assert_eq!(cm.initial_reply.status, RelayStatus::MediaBound);
        for i in 0..MAX_EARLY_HOST_MEDIA_FRAMES {
            match cm.rx.try_recv() {
                Ok(RelayOutbound::Data(b)) => assert_eq!(b.as_ref(), vec![i as u8; 16].as_slice()),
                other => panic!("expected early media frame {i}, got {other:?}"),
            }
        }

        // Fill extra_pairs up to MAX_EXTRA_PAIRS_PER_ROOM (16) and verify 17th is rejected.
        for cid in 2..=(MAX_EXTRA_PAIRS_PER_ROOM as u64 + 1) {
            let _hs = hub.register(&reg_pkt(Role::Host, Channel::Control, "r-cap", "tok", 0));
            let c = hub.register(&reg_pkt(Role::Client, Channel::Control, "r-cap", "tok", cid));
            assert!(c.accepted);
            assert_eq!(c.initial_reply.status, RelayStatus::PeerPaired);
        }
        let _hs_extra = hub.register(&reg_pkt(Role::Host, Channel::Control, "r-cap", "tok", 0));
        let rejected = hub.register(&reg_pkt(Role::Client, Channel::Control, "r-cap", "tok", 999));
        assert!(!rejected.accepted);
        assert_eq!(rejected.initial_reply.status, RelayStatus::AuthRejected);
    }

    #[test]
    fn preview_watcher_tracks_highest_quality_tier_and_cleans_up() {
        let hub = RelayHub::new("tok".to_string());
        let mut rx = hub.subscribe_preview_watch_state();
        assert_eq!(*rx.borrow(), (false, PREVIEW_TIER_HD));

        let w1 = hub.register_preview_watcher_with_quality("standard");
        assert_eq!(*rx.borrow_and_update(), (true, PREVIEW_TIER_STANDARD));
        assert!(hub.has_preview_watchers());

        let w2 = hub.register_preview_watcher_with_quality("ultra");
        assert_eq!(*rx.borrow_and_update(), (true, PREVIEW_TIER_ULTRA));

        hub.update_preview_watcher_quality(w2, "hd");
        assert_eq!(*rx.borrow_and_update(), (true, PREVIEW_TIER_HD));

        hub.unregister_preview_watcher_by_id(w2);
        assert_eq!(*rx.borrow_and_update(), (true, PREVIEW_TIER_STANDARD));

        hub.unregister_preview_watcher_by_id(w1);
        assert_eq!(*rx.borrow_and_update(), (false, PREVIEW_TIER_HD));
        assert!(!hub.has_preview_watchers());
    }

    #[test]
    fn auth_fail_limiter_evicts_oldest_and_loss_packing_clamps_and_expires() {
        let mut limiter = AuthFailLimiter::new(2);
        let now = Instant::now();
        for i in 0..MAX_TRACKED_AUTH_IPS {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from((0x0a00_0000u32) + i as u32));
            limiter.record_failure(ip, now);
        }
        let attacker: IpAddr = "203.0.113.99".parse().unwrap();
        limiter.record_failure(attacker, now);
        limiter.record_failure(attacker, now);
        assert!(
            limiter.is_limited(attacker, now),
            "new attacker IP must be tracked via oldest-entry eviction"
        );

        let ts = 1_700_000_000_000u64;
        let packed = pack_loss_pm(u16::MAX, ts);
        assert_eq!(unpack_fresh_loss_pm(packed, ts + 100), NOISE_LOSS_MAX_PM);
        assert_eq!(unpack_fresh_loss_pm(packed, ts + NOISE_LOSS_STALE_MS + 1), 0);
    }

    #[test]
    fn preview_cache_enforces_max_len_and_clears_blob_when_watchers_drop_to_zero() {
        let hub = RelayHub::new("tok".to_string());
        let dir_id = hub.next_directory_id();
        hub.announce_host(
            dir_id,
            OnlineHostInfo {
                room_id: "r-prev".into(),
                host_name: "Host".into(),
                host_id_pub_hex: "aa".repeat(32),
                width: 1920,
                height: 1080,
                fps: 60,
                in_session: false,
                active_client_name: None,
                online_since_ms: 1,
                locked: false,
                screen_state: "active".into(),
                platform: "windows".into(),
            },
        );
        let wid = hub.register_preview_watcher_with_quality("hd");
        assert!(!hub.update_host_preview(
            dir_id,
            HostPreviewSnapshot {
                room_id: "r-prev".into(),
                host_id_pub_hex: "aa".repeat(32),
                screen_state: "active".into(),
                locked: false,
                width: 640,
                height: 360,
                captured_at_ms: 2,
                preview_b64: Some(Arc::from("X".repeat(MAX_PREVIEW_B64_LEN + 1))),
            },
        ));
        assert!(hub.update_host_preview(
            dir_id,
            HostPreviewSnapshot {
                room_id: "r-prev".into(),
                host_id_pub_hex: "aa".repeat(32),
                screen_state: "active".into(),
                locked: false,
                width: 640,
                height: 360,
                captured_at_ms: 3,
                preview_b64: Some(Arc::from("data")),
            },
        ));
        assert_eq!(
            hub.list_host_previews()[0].preview_b64.as_deref(),
            Some("data")
        );
        hub.unregister_preview_watcher_by_id(wid);
        assert!(hub.list_host_previews()[0].preview_b64.is_none());
    }

    #[test]
    fn register_noise_udp_accepts_preauthenticated_empty_and_psk_hex_tokens() {
        let hub = RelayHub::new("raw-secret-token".to_string());
        let h = hub.register_noise_udp(&reg_pkt(Role::Host, Channel::Control, "r-n", "", 0), Some(1));
        assert!(h.accepted);
        let c = hub.register_noise_udp(
            &reg_pkt(Role::Client, Channel::Control, "r-n", "deadbeef", 9),
            Some(2),
        );
        assert!(c.accepted);
        assert_eq!(c.initial_reply.status, RelayStatus::PeerPaired);
    }
}
