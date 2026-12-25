//! Single-port pure-UDP `Noise-IKpsk2` true 0-RTT protocol, selective-ACK reliable stream,
//! sliding-window replay guard, packet-loss estimator, and adaptive RS-FEC selector.
//!
//! Designed for zero-certificate, zero-TCP, `mihomo TUN` + `VLESS Reality` friendly single-port
//! UDP relay (`<= 1150` bytes per outer UDP packet):
//! - Outer `0x10` (`PKT_INIT_0RTT`): `type(1) | client_sid(4) | client_ephem_pub(32) | mac1(16) | AEAD(ts_ms(8) | flags(4) | early_payload)`
//! - Outer `0x11` (`PKT_INIT_RESP`): `type(1) | client_sid(4) | server_sid(4) | server_ephem_pub(32) | AEAD(server_ts_ms(8) | early_resp)`
//! - Outer `0x12` (`PKT_DATA`):      `type(1) | remote_sid(4) | pkt_nonce(8) | AEAD(inner_type(1) | payload)`
//!
//! Security properties:
//! - Constant-time `mac1` keyed by `PSK` is verified **before** any X25519 DH or replay allocation;
//!   unauthorized packets are silently dropped with 0 bytes replied (zero scan surface, zero DDoS amplification).
//! - Rejects all-zero X25519 shared secrets.
//! - 0-RTT replay protection combines ±30s timestamp window + 65s bounded `client_ephem_pub` dedup cache.
//! - Transport `0x12` uses a 256-packet sliding replay window and strict per-direction ChaCha20-Poly1305 AEAD keys.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use ring::aead::{Aad, LessSafeKey, Nonce as RingNonce, UnboundKey, CHACHA20_POLY1305};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use crate::aead::MAX_WIRE_RECORD_LEN;
use crate::error::ProtoError;

type HmacSha256 = Hmac<Sha256>;

/// Hard outer UDP packet ceiling keeping packets unfragmented through `mihomo TUN` + `VLESS XUDP`.
pub const NOISE_UDP_MAX_PACKET_BYTES: usize = 1150;

pub const NOISE_UDP_PKT_INIT_0RTT: u8 = 0x10;
pub const NOISE_UDP_PKT_INIT_RESP: u8 = 0x11;
pub const NOISE_UDP_PKT_DATA: u8 = 0x12;

pub const NOISE_INNER_REL_DATA: u8 = 0x01;
pub const NOISE_INNER_REL_ACK: u8 = 0x02;
pub const NOISE_INNER_MEDIA_DGRAM: u8 = 0x03;
pub const NOISE_INNER_KEEPALIVE: u8 = 0x04;
pub const NOISE_INNER_CLOSE: u8 = 0x05;

pub const NOISE_STREAM_CONTROL_OR_DIR: u8 = 0;
pub const NOISE_STREAM_RELIABLE_MEDIA: u8 = 1;

/// Maximum reliable stream chunk payload bytes (fits inside `1150B` outer packet with all headers + AEAD tag).
pub const NOISE_REL_MAX_CHUNK_BYTES: usize = 1080;
/// Maximum FEC media datagram bytes carried inside `NOISE_INNER_MEDIA_DGRAM` (`<= 1150B` outer packet).
pub const NOISE_MEDIA_MAX_DGRAM_BYTES: usize = 1100;
/// Maximum encrypted 0-RTT early payload bytes inside `PKT_INIT_0RTT`.
pub const NOISE_INIT_MAX_EARLY_PAYLOAD: usize = 960;

pub const NOISE_INIT_TIMESTAMP_WINDOW_MS: u64 = 30_000;
pub const NOISE_REPLAY_CACHE_TTL_SECS: u64 = 65;
pub const NOISE_REPLAY_CACHE_MAX_ENTRIES: usize = 16_384;

/// Early-payload / stream-0 prefix marking JSON directory RPC commands on the single UDP port.
pub const NOISE_DIR_EARLY_PREFIX: &[u8] = b"DIR:";

/// Capability tag appended to `RelayReply.reason` when a `NoiseUdp` session is paired with a
/// stream-only peer (e.g., `NoiseTcp`), instructing `NoiseUdpTransport` to send media over
/// reliable Stream 1 instead of unreliable `NOISE_INNER_MEDIA_DGRAM` datagrams.
pub const NOISE_NO_DGRAM_CAP_TAG: &str = "no-dgram=1";

const INIT_HEADER_BEFORE_MAC_LEN: usize = 1 + 4 + 32; // 37
const INIT_MAC1_LEN: usize = 16;
const INIT_HEADER_LEN: usize = INIT_HEADER_BEFORE_MAC_LEN + INIT_MAC1_LEN; // 53
const INIT_BODY_PREFIX_LEN: usize = 8 + 4; // ts_ms + flags = 12
const INIT_RESP_HEADER_LEN: usize = 1 + 4 + 4 + 32; // 41
const INIT_RESP_PREFIX_LEN: usize = 8; // server_ts_ms
const DATA_HEADER_LEN: usize = 1 + 4 + 8; // 13
const AEAD_TAG_BYTES: usize = 16;
const REL_DATA_HEADER_LEN: usize = 1 + 4 + 1; // stream_id + seq + flags = 6
const REL_ACK_HEADER_LEN: usize = 1 + 4 + 8 + 2; // stream_id + cum_ack + sack_bits + rx_loss_permille = 15

const REL_FLAG_MSG_START: u8 = 0x01;
const REL_FLAG_MSG_END: u8 = 0x02;
const REL_SEND_WINDOW: usize = 192;
const MAX_REL_TX_QUEUE_CHUNKS: usize = 2048;
const REL_MAX_REORDER_BUF: usize = 512;
const REL_MIN_RTO: Duration = Duration::from_millis(60);
const REL_MAX_RTO: Duration = Duration::from_millis(3000);
const REL_DEFAULT_SRTT: Duration = Duration::from_millis(120);
const REL_FAST_RTX_SACK_GAPS: u8 = 2;

const MAX_DIRECTORY_WIRE_MSG_LEN: usize = 512 * 1024;
const LOSS_WINDOW_DURATION: Duration = Duration::from_secs(1);

#[inline]
fn seq_after(a: u32, b: u32) -> bool {
    a != 0 && b != 0 && a != b && a.wrapping_sub(b) < (u32::MAX / 2)
}

#[inline]
fn seq_after_or_eq(a: u32, b: u32) -> bool {
    a != 0 && b != 0 && (a == b || a.wrapping_sub(b) < (u32::MAX / 2))
}

#[inline]
fn seq_dist(hi: u32, lo: u32) -> Option<u32> {
    if hi == 0 || lo == 0 || hi == lo {
        return None;
    }
    let raw = hi.wrapping_sub(lo);
    if raw >= (u32::MAX / 2) {
        return None;
    }
    // Skip sequence number 0 when wrapping from u32::MAX -> 1.
    Some(if hi < lo { raw - 1 } else { raw })
}

#[inline]
fn prev_nonzero_seq(seq: u32) -> u32 {
    if seq <= 1 {
        u32::MAX
    } else {
        seq - 1
    }
}

/// User-configurable RS-FEC mode for UDP media datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FecMode {
    /// Zero parity overhead on clean links (e.g., `VLESS Reality` TCP tunnel); automatically
    /// ramps RS-FEC up to 15%-25% when measured packet loss exceeds 0.5%.
    #[default]
    Auto,
    /// Always emit RS-FEC parity shards regardless of measured loss.
    Always,
    /// Disable RS-FEC parity shards permanently (compact 14B header data shards only).
    Off,
}

impl FecMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Off => "off",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "always" | "on" => Self::Always,
            "off" | "disabled" | "none" => Self::Off,
            _ => Self::Auto,
        }
    }
}

/// Platform type reported by online hosts in the single-port directory (preparing Phase 2 Android host).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPlatform {
    #[default]
    Windows,
    Android,
}

impl HostPlatform {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Android => "android",
        }
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "android" => Self::Android,
            _ => Self::Windows,
        }
    }
}

/// Generates a fresh static X25519 keypair `(priv_bytes, pub_bytes)` for a `relay-server`.
pub fn generate_noise_static_keypair() -> ([u8; 32], [u8; 32]) {
    let secret = StaticSecret::random_from_rng(OsRng);
    let public = X25519PublicKey::from(&secret);
    (secret.to_bytes(), public.to_bytes())
}

/// Derives the X25519 public key corresponding to `priv_bytes`.
pub fn noise_pub_from_priv(priv_bytes: &[u8; 32]) -> [u8; 32] {
    let secret = StaticSecret::from(*priv_bytes);
    X25519PublicKey::from(&secret).to_bytes()
}

/// Generates a random non-zero `u32` session identifier.
pub fn random_session_id() -> u32 {
    loop {
        let v = OsRng.next_u32();
        if v != 0 {
            return v;
        }
    }
}

/// Converts a `relay_token` string into a fixed 32-byte `PSK`:
/// exact 64-char hex strings decode directly; arbitrary strings derive via domain-separated SHA-256.
pub fn derive_psk_bytes(relay_token: &str) -> [u8; 32] {
    let trimmed = relay_token.trim();
    if trimmed.len() == 64 {
        if let Ok(raw) = hex::decode(trimmed) {
            if let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) {
                return arr;
            }
        }
    }
    let mut h = Sha256::new();
    h.update(b"rp-noise-psk-v1");
    h.update(trimmed.as_bytes());
    h.finalize().into()
}

fn is_all_zero(bytes: &[u8; 32]) -> bool {
    bool::from(bytes.ct_eq(&[0u8; 32]))
}

/// Computes the 16-byte `mac1` PSK authentication tag placed in `PKT_INIT_0RTT[37..53]`.
pub fn compute_mac1(psk: &[u8; 32], header_before_mac: &[u8], body_after_mac: &[u8]) -> [u8; 16] {
    let mut kh = Sha256::new();
    kh.update(b"rp-mac1-v1");
    kh.update(psk);
    let mac_key: [u8; 32] = kh.finalize().into();

    let mut mac = <HmacSha256 as Mac>::new_from_slice(&mac_key).expect("HMAC accepts 32-byte key");
    mac.update(header_before_mac);
    mac.update(body_after_mac);
    let full = mac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

fn verify_mac1(
    psk: &[u8; 32],
    header_before_mac: &[u8],
    body_after_mac: &[u8],
    provided: &[u8],
) -> bool {
    if provided.len() != INIT_MAC1_LEN {
        return false;
    }
    let expected = compute_mac1(psk, header_before_mac, body_after_mac);
    bool::from(expected.ct_eq(provided))
}

fn derive_init_prk_and_key(
    server_pub: &[u8; 32],
    client_ephem_pub: &[u8; 32],
    dh_es: &[u8; 32],
    psk: &[u8; 32],
) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let mut salt_h = Sha256::new();
    salt_h.update(b"rp-ikpsk2-init-v1");
    salt_h.update(server_pub);
    salt_h.update(client_ephem_pub);
    let salt: [u8; 32] = salt_h.finalize().into();

    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(dh_es);
    ikm[32..].copy_from_slice(psk);

    let (prk_arr, hk) = Hkdf::<Sha256>::extract(Some(&salt), &ikm[..]);
    let mut prk = Zeroizing::new([0u8; 32]);
    prk.copy_from_slice(prk_arr.as_slice());

    let mut init_key = Zeroizing::new([0u8; 32]);
    hk.expand(b"c2s-0rtt-key", &mut *init_key)
        .expect("HKDF expand 32 bytes");
    (prk, init_key)
}

fn derive_transport_keys(
    init_prk: &[u8; 32],
    dh_ee: &[u8; 32],
    psk: &[u8; 32],
) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(dh_ee);
    ikm[32..].copy_from_slice(psk);

    let hk = Hkdf::<Sha256>::new(Some(init_prk), &ikm[..]);
    let mut k_c2s = Zeroizing::new([0u8; 32]);
    let mut k_s2c = Zeroizing::new([0u8; 32]);
    hk.expand(b"tr-c2s", &mut *k_c2s)
        .expect("HKDF expand c2s");
    hk.expand(b"tr-s2c", &mut *k_s2c)
        .expect("HKDF expand s2c");
    (k_c2s, k_s2c)
}

fn nonce96_from_u64(n: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[4..12].copy_from_slice(&n.to_be_bytes());
    out
}

/// Bounded anti-replay cache storing recently accepted `client_ephem_pub` values for `65s`
/// with O(1) amortized FIFO TTL pruning.
#[derive(Debug)]
pub struct NoiseInitReplayCache {
    seen: HashMap<[u8; 32], Instant>,
    order: VecDeque<([u8; 32], Instant)>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for NoiseInitReplayCache {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseInitReplayCache {
    pub fn new() -> Self {
        Self {
            seen: HashMap::new(),
            order: VecDeque::new(),
            ttl: Duration::from_secs(NOISE_REPLAY_CACHE_TTL_SECS),
            max_entries: NOISE_REPLAY_CACHE_MAX_ENTRIES,
        }
    }

    pub fn prune(&mut self, now: Instant) {
        let ttl = self.ttl;
        while let Some(&(key, ts)) = self.order.front() {
            if now.checked_duration_since(ts).is_some_and(|age| age > ttl) {
                self.order.pop_front();
                if self.seen.get(&key).copied() == Some(ts) {
                    self.seen.remove(&key);
                }
            } else {
                break;
            }
        }
    }

    pub fn contains(&mut self, ephem_pub: &[u8; 32], now: Instant) -> bool {
        self.prune(now);
        matches!(
            self.seen.get(ephem_pub),
            Some(ts) if now.saturating_duration_since(*ts) <= self.ttl
        )
    }

    pub fn insert(&mut self, ephem_pub: [u8; 32], now: Instant) {
        self.prune(now);
        if !self.seen.contains_key(&ephem_pub) {
            while self.seen.len() >= self.max_entries {
                let Some((oldest, ts)) = self.order.pop_front() else {
                    break;
                };
                if self.seen.get(&oldest).copied() == Some(ts) {
                    self.seen.remove(&oldest);
                }
            }
        }
        self.seen.insert(ephem_pub, now);
        self.order.push_back((ephem_pub, now));
    }
}

/// Client state awaiting `PKT_INIT_RESP` (`0x11`) to finish the `Noise-IKpsk2` handshake.
pub struct NoiseClientPending {
    pub client_sid: u32,
    client_ephem_priv: Zeroizing<[u8; 32]>,
    init_prk: Zeroizing<[u8; 32]>,
    psk: Zeroizing<[u8; 32]>,
}

/// Symmetric session keys derived upon completing `Noise-IKpsk2`.
#[derive(Clone)]
pub struct NoiseSessionKeys {
    pub local_sid: u32,
    pub remote_sid: u32,
    pub tx_key: Zeroizing<[u8; 32]>,
    pub rx_key: Zeroizing<[u8; 32]>,
}

/// Result returned by [`accept_0rtt`] after `mac1`, anti-replay, AEAD, and timestamp verification pass.
pub struct NoiseServerAccepted {
    pub client_sid: u32,
    pub server_sid: u32,
    pub server_ephem_pub: [u8; 32],
    pub k_c2s: Zeroizing<[u8; 32]>,
    pub k_s2c: Zeroizing<[u8; 32]>,
    pub early_payload: Vec<u8>,
    pub client_flags: u32,
}

impl NoiseServerAccepted {
    /// Encodes `PKT_INIT_RESP` (`0x11`) encrypted under `k_s2c` (`nonce = 0`), optionally carrying
    /// an encrypted 0-RTT response payload (e.g., directory JSON or initial `RelayReply`).
    pub fn encode_init_resp(
        &self,
        server_now_ms: u64,
        early_resp: &[u8],
    ) -> Result<Vec<u8>, ProtoError> {
        let mut header = [0u8; INIT_RESP_HEADER_LEN];
        header[0] = NOISE_UDP_PKT_INIT_RESP;
        header[1..5].copy_from_slice(&self.client_sid.to_be_bytes());
        header[5..9].copy_from_slice(&self.server_sid.to_be_bytes());
        header[9..41].copy_from_slice(&self.server_ephem_pub);

        let mut plaintext = Vec::with_capacity(INIT_RESP_PREFIX_LEN + early_resp.len());
        plaintext.extend_from_slice(&server_now_ms.to_be_bytes());
        plaintext.extend_from_slice(early_resp);

        let cipher = ChaCha20Poly1305::new_from_slice(&*self.k_s2c)
            .map_err(|_| ProtoError::InvalidKeyOrDh)?;
        let nonce = nonce96_from_u64(0);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: &header,
                },
            )
            .map_err(|_| ProtoError::AeadError)?;

        let mut out = Vec::with_capacity(INIT_RESP_HEADER_LEN + ct.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn into_session_keys(self) -> NoiseSessionKeys {
        NoiseSessionKeys {
            local_sid: self.server_sid,
            remote_sid: self.client_sid,
            tx_key: self.k_s2c,
            rx_key: self.k_c2s,
        }
    }
}

/// Builds a `PKT_INIT_0RTT` (`0x10`) packet encrypting `early_payload` directly in the first UDP datagram.
pub fn initiate_0rtt(
    server_pub: &[u8; 32],
    psk: &[u8; 32],
    client_sid: u32,
    now_ms: u64,
    early_payload: &[u8],
) -> Result<(NoiseClientPending, Vec<u8>), ProtoError> {
    if is_all_zero(server_pub) || client_sid == 0 {
        return Err(ProtoError::InvalidKeyOrDh);
    }
    if early_payload.len() > NOISE_INIT_MAX_EARLY_PAYLOAD {
        return Err(ProtoError::OversizedPayload {
            len: early_payload.len(),
            max: NOISE_INIT_MAX_EARLY_PAYLOAD,
        });
    }

    let ephem_priv = StaticSecret::random_from_rng(OsRng);
    let ephem_pub = X25519PublicKey::from(&ephem_priv);
    let srv_pub = X25519PublicKey::from(*server_pub);
    let dh_es = ephem_priv.diffie_hellman(&srv_pub);
    let dh_es_bytes = Zeroizing::new(*dh_es.as_bytes());
    if is_all_zero(&dh_es_bytes) {
        return Err(ProtoError::InvalidKeyOrDh);
    }

    let (init_prk, init_key) =
        derive_init_prk_and_key(server_pub, ephem_pub.as_bytes(), &dh_es_bytes, psk);

    let mut header_before_mac = [0u8; INIT_HEADER_BEFORE_MAC_LEN];
    header_before_mac[0] = NOISE_UDP_PKT_INIT_0RTT;
    header_before_mac[1..5].copy_from_slice(&client_sid.to_be_bytes());
    header_before_mac[5..37].copy_from_slice(ephem_pub.as_bytes());

    let mut plaintext = Vec::with_capacity(INIT_BODY_PREFIX_LEN + early_payload.len());
    plaintext.extend_from_slice(&now_ms.to_be_bytes());
    plaintext.extend_from_slice(&1u32.to_be_bytes());
    plaintext.extend_from_slice(early_payload);

    let cipher =
        ChaCha20Poly1305::new_from_slice(&*init_key).map_err(|_| ProtoError::InvalidKeyOrDh)?;
    let nonce = nonce96_from_u64(0);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plaintext,
                aad: &header_before_mac,
            },
        )
        .map_err(|_| ProtoError::AeadError)?;

    let mac1 = compute_mac1(psk, &header_before_mac, &ct);
    let mut packet = Vec::with_capacity(INIT_HEADER_LEN + ct.len());
    packet.extend_from_slice(&header_before_mac);
    packet.extend_from_slice(&mac1);
    packet.extend_from_slice(&ct);

    let pending = NoiseClientPending {
        client_sid,
        client_ephem_priv: Zeroizing::new(ephem_priv.to_bytes()),
        init_prk,
        psk: Zeroizing::new(*psk),
    };
    Ok((pending, packet))
}

impl NoiseClientPending {
    /// Verifies and decrypts `PKT_INIT_RESP` (`0x11`), deriving the bidirectional transport keys.
    pub fn complete_handshake(
        &self,
        packet: &[u8],
    ) -> Result<(NoiseSessionKeys, u64, Vec<u8>), ProtoError> {
        if packet.len() < INIT_RESP_HEADER_LEN + INIT_RESP_PREFIX_LEN + AEAD_TAG_BYTES {
            return Err(ProtoError::Truncated {
                expected: INIT_RESP_HEADER_LEN + INIT_RESP_PREFIX_LEN + AEAD_TAG_BYTES,
                actual: packet.len(),
            });
        }
        if packet[0] != NOISE_UDP_PKT_INIT_RESP {
            return Err(ProtoError::InvalidMagic);
        }
        let echoed_client_sid = u32::from_be_bytes(packet[1..5].try_into().unwrap());
        let server_sid = u32::from_be_bytes(packet[5..9].try_into().unwrap());
        if echoed_client_sid != self.client_sid || server_sid == 0 {
            return Err(ProtoError::InvalidPayload("mismatched noise session id".into()));
        }
        let mut srv_ephem_bytes = [0u8; 32];
        srv_ephem_bytes.copy_from_slice(&packet[9..41]);
        if is_all_zero(&srv_ephem_bytes) {
            return Err(ProtoError::InvalidKeyOrDh);
        }

        let client_ephem = StaticSecret::from(*self.client_ephem_priv);
        let srv_ephem = X25519PublicKey::from(srv_ephem_bytes);
        let dh_ee = client_ephem.diffie_hellman(&srv_ephem);
        let dh_ee_bytes = Zeroizing::new(*dh_ee.as_bytes());
        if is_all_zero(&dh_ee_bytes) {
            return Err(ProtoError::InvalidKeyOrDh);
        }

        let (k_c2s, k_s2c) = derive_transport_keys(&self.init_prk, &dh_ee_bytes, &self.psk);
        let cipher =
            ChaCha20Poly1305::new_from_slice(&*k_s2c).map_err(|_| ProtoError::InvalidKeyOrDh)?;
        let nonce = nonce96_from_u64(0);
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &packet[INIT_RESP_HEADER_LEN..],
                    aad: &packet[..INIT_RESP_HEADER_LEN],
                },
            )
            .map_err(|_| ProtoError::AeadError)?;

        if plaintext.len() < INIT_RESP_PREFIX_LEN {
            return Err(ProtoError::Truncated {
                expected: INIT_RESP_PREFIX_LEN,
                actual: plaintext.len(),
            });
        }
        let server_now_ms = u64::from_be_bytes(plaintext[..8].try_into().unwrap());
        let early_resp = plaintext[8..].to_vec();
        Ok((
            NoiseSessionKeys {
                local_sid: self.client_sid,
                remote_sid: server_sid,
                tx_key: k_c2s,
                rx_key: k_s2c,
            },
            server_now_ms,
            early_resp,
        ))
    }
}

/// Validates and accepts a `PKT_INIT_0RTT` (`0x10`) packet on the server.
/// Returns `None` on ANY failure so the caller drops the datagram silently (0 bytes replied).
pub fn accept_0rtt(
    server_priv: &[u8; 32],
    server_pub: &[u8; 32],
    psk: &[u8; 32],
    replay_cache: &mut NoiseInitReplayCache,
    packet: &[u8],
    now_ms: u64,
    now_inst: Instant,
) -> Option<NoiseServerAccepted> {
    if packet.len() < INIT_HEADER_LEN + INIT_BODY_PREFIX_LEN + AEAD_TAG_BYTES {
        return None;
    }
    if packet.len() > NOISE_UDP_MAX_PACKET_BYTES + 128 {
        return None;
    }
    if packet[0] != NOISE_UDP_PKT_INIT_0RTT {
        return None;
    }
    let client_sid = u32::from_be_bytes(packet[1..5].try_into().ok()?);
    if client_sid == 0 {
        return None;
    }

    let header_before_mac = &packet[..INIT_HEADER_BEFORE_MAC_LEN];
    let mac1 = &packet[INIT_HEADER_BEFORE_MAC_LEN..INIT_HEADER_LEN];
    let ct = &packet[INIT_HEADER_LEN..];

    // Constant-time PSK mac1 gate BEFORE any X25519 DH or replay-cache allocation.
    if !verify_mac1(psk, header_before_mac, ct, mac1) {
        return None;
    }

    let mut client_ephem_bytes = [0u8; 32];
    client_ephem_bytes.copy_from_slice(&packet[5..37]);
    if is_all_zero(&client_ephem_bytes) {
        return None;
    }
    if replay_cache.contains(&client_ephem_bytes, now_inst) {
        return None;
    }

    let srv_priv = StaticSecret::from(*server_priv);
    let client_ephem = X25519PublicKey::from(client_ephem_bytes);
    let dh_es = srv_priv.diffie_hellman(&client_ephem);
    let dh_es_bytes = Zeroizing::new(*dh_es.as_bytes());
    if is_all_zero(&dh_es_bytes) {
        return None;
    }

    let (init_prk, init_key) =
        derive_init_prk_and_key(server_pub, &client_ephem_bytes, &dh_es_bytes, psk);
    let cipher = ChaCha20Poly1305::new_from_slice(&*init_key).ok()?;
    let nonce = nonce96_from_u64(0);
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: ct,
                aad: header_before_mac,
            },
        )
        .ok()?;
    if plaintext.len() < INIT_BODY_PREFIX_LEN {
        return None;
    }

    let ts_ms = u64::from_be_bytes(plaintext[0..8].try_into().ok()?);
    if now_ms.abs_diff(ts_ms) > NOISE_INIT_TIMESTAMP_WINDOW_MS {
        return None;
    }
    let client_flags = u32::from_be_bytes(plaintext[8..12].try_into().ok()?);
    let early_payload = plaintext[12..].to_vec();

    // Commit to anti-replay cache only after AEAD + timestamp verification succeed.
    replay_cache.insert(client_ephem_bytes, now_inst);

    let srv_ephem_priv = StaticSecret::random_from_rng(OsRng);
    let srv_ephem_pub = X25519PublicKey::from(&srv_ephem_priv);
    let dh_ee = srv_ephem_priv.diffie_hellman(&client_ephem);
    let dh_ee_bytes = Zeroizing::new(*dh_ee.as_bytes());
    if is_all_zero(&dh_ee_bytes) {
        return None;
    }
    let (k_c2s, k_s2c) = derive_transport_keys(&init_prk, &dh_ee_bytes, psk);
    let server_sid = random_session_id();

    Some(NoiseServerAccepted {
        client_sid,
        server_sid,
        server_ephem_pub: srv_ephem_pub.to_bytes(),
        k_c2s,
        k_s2c,
        early_payload,
        client_flags,
    })
}

/// 1024-packet sliding anti-replay window for authenticated `PKT_DATA` nonces (`>= 1`).
#[derive(Debug, Default)]
struct SlidingNonceWindow {
    highest: u64,
    bitmap: [u64; 16], // bit i represents `highest - i` for i in 0..1024
}

impl SlidingNonceWindow {
    const WINDOW_SIZE: u64 = 1024;

    fn is_duplicate(&self, nonce: u64) -> bool {
        if nonce == 0 {
            return true;
        }
        if self.highest == 0 || nonce > self.highest {
            return false;
        }
        let diff = self.highest - nonce;
        if diff >= Self::WINDOW_SIZE {
            return true;
        }
        let word = (diff / 64) as usize;
        let bit = diff % 64;
        (self.bitmap[word] & (1u64 << bit)) != 0
    }

    fn mark_seen(&mut self, nonce: u64) {
        if nonce == 0 {
            return;
        }
        if self.highest == 0 {
            self.highest = nonce;
            self.bitmap = [0u64; 16];
            self.bitmap[0] = 1;
            return;
        }
        if nonce > self.highest {
            let shift = nonce - self.highest;
            if shift >= Self::WINDOW_SIZE {
                self.bitmap = [0u64; 16];
                self.bitmap[0] = 1;
            } else {
                let word_shift = (shift / 64) as usize;
                let bit_shift = (shift % 64) as u32;
                let mut next = [0u64; 16];
                for i in 0..16 {
                    let src_idx = i + word_shift;
                    if src_idx < 16 {
                        next[src_idx] |= self.bitmap[i] << bit_shift;
                        if bit_shift > 0 && src_idx + 1 < 16 {
                            next[src_idx + 1] |= self.bitmap[i] >> (64 - bit_shift);
                        }
                    }
                }
                next[0] |= 1;
                self.bitmap = next;
            }
            self.highest = nonce;
        } else {
            let diff = self.highest - nonce;
            if diff < Self::WINDOW_SIZE {
                let word = (diff / 64) as usize;
                let bit = diff % 64;
                self.bitmap[word] |= 1u64 << bit;
            }
        }
    }
}

/// Rolling 1-second packet loss estimator derived from received authenticated `pkt_nonce` values.
#[derive(Debug)]
struct RxLossTracker {
    window_start: Instant,
    window_min_new_nonce: Option<u64>,
    window_max_nonce: u64,
    prev_window_max_nonce: Option<u64>,
    prev_window_last_rx_at: Option<Instant>,
    window_last_rx_at: Option<Instant>,
    window_new_received: u64,
    last_permille: u16,
}

impl Default for RxLossTracker {
    fn default() -> Self {
        Self {
            window_start: Instant::now(),
            window_min_new_nonce: None,
            window_max_nonce: 0,
            prev_window_max_nonce: None,
            prev_window_last_rx_at: None,
            window_last_rx_at: None,
            window_new_received: 0,
            last_permille: 0,
        }
    }
}

impl RxLossTracker {
    fn record(&mut self, nonce: u64, now: Instant) {
        if now.saturating_duration_since(self.window_start) >= LOSS_WINDOW_DURATION {
            self.flush(now);
        }
        // Ignore late reordered packets already belonging to an earlier window so a single
        // straggler crossing a 1s boundary cannot inflate `expected` and pin max FEC for 10s.
        if self.prev_window_max_nonce.is_some_and(|pm| nonce <= pm) {
            return;
        }
        self.window_last_rx_at = Some(now);
        match self.window_min_new_nonce {
            None => {
                self.window_min_new_nonce = Some(nonce);
                self.window_max_nonce = nonce;
            }
            Some(min_n) => {
                if nonce < min_n {
                    self.window_min_new_nonce = Some(nonce);
                }
                if nonce > self.window_max_nonce {
                    self.window_max_nonce = nonce;
                }
            }
        }
        self.window_new_received += 1;
    }

    fn flush(&mut self, now: Instant) {
        if let Some(min_n) = self.window_min_new_nonce {
            let continuous = self
                .prev_window_last_rx_at
                .is_some_and(|t| self.window_start.saturating_duration_since(t) < Duration::from_secs(2));
            let expected = match self.prev_window_max_nonce {
                Some(pm) if continuous && min_n > pm => self.window_max_nonce.saturating_sub(pm),
                _ => self.window_max_nonce.saturating_sub(min_n).saturating_add(1),
            };
            if expected >= 8 {
                let lost = expected.saturating_sub(self.window_new_received);
                let pm = ((lost.saturating_mul(1000)) / expected).min(1000) as u16;
                self.last_permille = pm;
            } else {
                self.last_permille = 0;
            }
            self.prev_window_max_nonce = Some(self.window_max_nonce);
            self.prev_window_last_rx_at = self.window_last_rx_at;
        } else {
            // Reset stale loss on idle windows so recovery isn't stuck forever.
            self.last_permille = 0;
        }
        self.window_start = now;
        self.window_min_new_nonce = None;
        self.window_max_nonce = 0;
        self.window_last_rx_at = None;
        self.window_new_received = 0;
    }

    fn loss_permille(&mut self, now: Instant) -> u16 {
        if now.saturating_duration_since(self.window_start) >= LOSS_WINDOW_DURATION {
            self.flush(now);
        }
        self.last_permille
    }
}

/// Transmit half of a split [`NoiseDataCipher`], safe to move onto an independent writer task.
pub struct NoiseTxCipher {
    tx_cipher: LessSafeKey,
    pub remote_sid: u32,
    tx_nonce: u64,
}

impl NoiseTxCipher {
    /// Encrypts `(inner_type, payload)` directly into `out` (reusing `out`'s allocation).
    pub fn encrypt_packet_into(
        &mut self,
        inner_type: u8,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), ProtoError> {
        let nonce_val = self.tx_nonce;
        self.tx_nonce = self.tx_nonce.checked_add(1).ok_or(ProtoError::NonceOverflow)?;

        out.clear();
        out.reserve(DATA_HEADER_LEN + 1 + payload.len() + AEAD_TAG_BYTES);
        out.push(NOISE_UDP_PKT_DATA);
        out.extend_from_slice(&self.remote_sid.to_be_bytes());
        out.extend_from_slice(&nonce_val.to_be_bytes());
        out.push(inner_type);
        out.extend_from_slice(payload);

        let nonce = RingNonce::assume_unique_for_key(nonce96_from_u64(nonce_val));
        let tag = {
            let (header, pt) = out.split_at_mut(DATA_HEADER_LEN);
            self.tx_cipher
                .seal_in_place_separate_tag(nonce, Aad::from(&*header), pt)
                .map_err(|_| ProtoError::AeadError)?
        };
        out.extend_from_slice(tag.as_ref());
        Ok(())
    }

    pub fn encrypt_packet(&mut self, inner_type: u8, payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let mut out = Vec::with_capacity(DATA_HEADER_LEN + 1 + payload.len() + AEAD_TAG_BYTES);
        self.encrypt_packet_into(inner_type, payload, &mut out)?;
        Ok(out)
    }
}

/// Receive half of a split [`NoiseDataCipher`], safe to move onto an independent reader task.
pub struct NoiseRxCipher {
    rx_cipher: LessSafeKey,
    pub local_sid: u32,
    replay: SlidingNonceWindow,
    loss: RxLossTracker,
}

impl NoiseRxCipher {
    pub fn rx_loss_permille(&mut self, now: Instant) -> u16 {
        self.loss.loss_permille(now)
    }

    pub fn highest_rx_nonce(&self) -> u64 {
        self.replay.highest
    }

    /// Decrypts `packet` in-place, returning `(inner_type, payload_slice)` with zero heap allocations.
    pub fn decrypt_packet_in_place<'a>(
        &mut self,
        packet: &'a mut [u8],
        now: Instant,
    ) -> Result<(u8, &'a [u8]), ProtoError> {
        if packet.len() < DATA_HEADER_LEN + 1 + AEAD_TAG_BYTES {
            return Err(ProtoError::Truncated {
                expected: DATA_HEADER_LEN + 1 + AEAD_TAG_BYTES,
                actual: packet.len(),
            });
        }
        if packet[0] != NOISE_UDP_PKT_DATA {
            return Err(ProtoError::InvalidMagic);
        }
        let sid = u32::from_be_bytes(packet[1..5].try_into().unwrap());
        if sid != self.local_sid {
            return Err(ProtoError::InvalidPayload("wrong session id".into()));
        }
        let pkt_nonce = u64::from_be_bytes(packet[5..13].try_into().unwrap());
        if self.replay.is_duplicate(pkt_nonce) {
            return Err(ProtoError::ReplayNonce {
                nonce: pkt_nonce,
                last: self.replay.highest,
            });
        }
        let nonce = RingNonce::assume_unique_for_key(nonce96_from_u64(pkt_nonce));
        let (header, ct_and_tag) = packet.split_at_mut(DATA_HEADER_LEN);
        let plaintext = self
            .rx_cipher
            .open_in_place(nonce, Aad::from(&*header), ct_and_tag)
            .map_err(|_| ProtoError::AeadError)?;
        if plaintext.is_empty() {
            return Err(ProtoError::Truncated {
                expected: 1,
                actual: 0,
            });
        }
        self.replay.mark_seen(pkt_nonce);
        self.loss.record(pkt_nonce, now);
        Ok((plaintext[0], &plaintext[1..]))
    }

    pub fn decrypt_packet(
        &mut self,
        packet: &[u8],
        now: Instant,
    ) -> Result<(u8, Vec<u8>), ProtoError> {
        let mut buf = packet.to_vec();
        let (inner_type, body) = self.decrypt_packet_in_place(&mut buf, now)?;
        Ok((inner_type, body.to_vec()))
    }
}

/// Authenticated bidirectional `PKT_DATA` (`0x12`) cipher wrapper using `ring::aead`
/// (`CHACHA20_POLY1305`) in-place with replay protection & loss tracking.
pub struct NoiseDataCipher {
    tx: NoiseTxCipher,
    rx: NoiseRxCipher,
    pub local_sid: u32,
    pub remote_sid: u32,
}

impl NoiseDataCipher {
    pub fn new(keys: NoiseSessionKeys) -> Self {
        let tx_unbound = UnboundKey::new(&CHACHA20_POLY1305, &*keys.tx_key)
            .expect("32-byte ChaCha20Poly1305 key");
        let rx_unbound = UnboundKey::new(&CHACHA20_POLY1305, &*keys.rx_key)
            .expect("32-byte ChaCha20Poly1305 key");
        Self {
            tx: NoiseTxCipher {
                tx_cipher: LessSafeKey::new(tx_unbound),
                remote_sid: keys.remote_sid,
                tx_nonce: 1,
            },
            rx: NoiseRxCipher {
                rx_cipher: LessSafeKey::new(rx_unbound),
                local_sid: keys.local_sid,
                replay: SlidingNonceWindow::default(),
                loss: RxLossTracker::default(),
            },
            local_sid: keys.local_sid,
            remote_sid: keys.remote_sid,
        }
    }

    /// Splits this bidirectional cipher into independent TX and RX halves for full-duplex TCP tasks.
    pub fn into_split(self) -> (NoiseTxCipher, NoiseRxCipher) {
        (self.tx, self.rx)
    }

    pub fn rx_loss_permille(&mut self, now: Instant) -> u16 {
        self.rx.rx_loss_permille(now)
    }

    pub fn highest_rx_nonce(&self) -> u64 {
        self.rx.highest_rx_nonce()
    }

    /// Encrypts `(inner_type, payload)` directly into `out` (reusing `out`'s allocation).
    pub fn encrypt_packet_into(
        &mut self,
        inner_type: u8,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), ProtoError> {
        self.tx.encrypt_packet_into(inner_type, payload, out)
    }

    pub fn encrypt_packet(&mut self, inner_type: u8, payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
        self.tx.encrypt_packet(inner_type, payload)
    }

    /// Decrypts `packet` in-place, returning `(inner_type, payload_slice)` with zero heap allocations.
    pub fn decrypt_packet_in_place<'a>(
        &mut self,
        packet: &'a mut [u8],
        now: Instant,
    ) -> Result<(u8, &'a [u8]), ProtoError> {
        self.rx.decrypt_packet_in_place(packet, now)
    }

    pub fn decrypt_packet(
        &mut self,
        packet: &[u8],
        now: Instant,
    ) -> Result<(u8, Vec<u8>), ProtoError> {
        self.rx.decrypt_packet(packet, now)
    }
}

/// Adaptive RS-FEC parity selector with 10-second hold-down hysteresis.
#[derive(Debug)]
pub struct AdaptiveFecSelector {
    mode: FecMode,
    active_parity_pct: u8,
    last_elevated_at: Option<Instant>,
    hold_down: Duration,
}

impl AdaptiveFecSelector {
    pub fn new(mode: FecMode) -> Self {
        Self {
            mode,
            active_parity_pct: 0,
            last_elevated_at: None,
            hold_down: Duration::from_secs(10),
        }
    }

    pub fn mode(&self) -> FecMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: FecMode) {
        self.mode = mode;
        if mode == FecMode::Off {
            self.active_parity_pct = 0;
            self.last_elevated_at = None;
        }
    }

    /// Explicitly escalates parity immediately upon receiving a downstream `PacketLoss` signal
    /// (e.g. `RequestIdr(PacketLoss)`) without waiting for a rolling loss window flush.
    pub fn record_packet_loss(&mut self, now: Instant) {
        if self.mode == FecMode::Auto {
            self.active_parity_pct = self.active_parity_pct.max(20);
            self.last_elevated_at = Some(now);
        }
    }

    pub fn select_parity_pct(
        &mut self,
        rx_loss_permille: u16,
        high_redundancy: bool,
        now: Instant,
    ) -> u8 {
        match self.mode {
            FecMode::Off => {
                self.active_parity_pct = 0;
                0
            }
            FecMode::Always => {
                let pct = if high_redundancy { 25 } else { 15 };
                self.active_parity_pct = pct;
                pct
            }
            FecMode::Auto => {
                let target = if rx_loss_permille >= 20 {
                    25
                } else if rx_loss_permille >= 2 {
                    if high_redundancy { 25 } else { 15 }
                } else {
                    0
                };
                let effective = if target > 0 {
                    self.active_parity_pct = target.max(self.active_parity_pct);
                    self.last_elevated_at = Some(now);
                    self.active_parity_pct
                } else if self.active_parity_pct > 0 {
                    let expired = self
                        .last_elevated_at
                        .is_none_or(|t| now.saturating_duration_since(t) >= self.hold_down);
                    if expired {
                        self.active_parity_pct = 0;
                        self.last_elevated_at = None;
                    }
                    self.active_parity_pct
                } else {
                    0
                };
                // Keyframes (IDR) and audio always keep >= 15% RS-FEC parity in Auto mode.
                if high_redundancy {
                    effective.max(15)
                } else {
                    effective
                }
            }
        }
    }
}

/// Decoded header for `NOISE_INNER_REL_DATA` (`0x01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelDataFrame {
    pub stream_id: u8,
    pub seq: u32,
    pub msg_start: bool,
    pub msg_end: bool,
    pub payload: Vec<u8>,
}

impl RelDataFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut flags = 0u8;
        if self.msg_start {
            flags |= REL_FLAG_MSG_START;
        }
        if self.msg_end {
            flags |= REL_FLAG_MSG_END;
        }
        let mut out = Vec::with_capacity(REL_DATA_HEADER_LEN + self.payload.len());
        out.push(self.stream_id);
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.push(flags);
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < REL_DATA_HEADER_LEN {
            return None;
        }
        let stream_id = buf[0];
        let seq = u32::from_be_bytes(buf[1..5].try_into().ok()?);
        let flags = buf[5];
        Some(Self {
            stream_id,
            seq,
            msg_start: (flags & REL_FLAG_MSG_START) != 0,
            msg_end: (flags & REL_FLAG_MSG_END) != 0,
            payload: buf[REL_DATA_HEADER_LEN..].to_vec(),
        })
    }
}

/// Decoded `NOISE_INNER_REL_ACK` (`0x02`) frame with 64-bit SACK bitmap and piggybacked loss permille.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelAckFrame {
    pub stream_id: u8,
    pub cum_ack: u32,
    /// Bit `i` (0..64) indicates chunk `cum_ack + 1 + i` has been received.
    pub sack_bits: u64,
    pub rx_loss_permille: u16,
}

impl RelAckFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(REL_ACK_HEADER_LEN);
        out.push(self.stream_id);
        out.extend_from_slice(&self.cum_ack.to_be_bytes());
        out.extend_from_slice(&self.sack_bits.to_be_bytes());
        out.extend_from_slice(&self.rx_loss_permille.to_be_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < REL_ACK_HEADER_LEN {
            return None;
        }
        Some(Self {
            stream_id: buf[0],
            cum_ack: u32::from_be_bytes(buf[1..5].try_into().ok()?),
            sack_bits: u64::from_be_bytes(buf[5..13].try_into().ok()?),
            rx_loss_permille: u16::from_be_bytes(buf[13..15].try_into().ok()?),
        })
    }
}

struct SentChunk {
    wire: Vec<u8>,
    first_sent: Instant,
    last_sent: Instant,
    retransmits: u8,
    higher_sacks: u8,
}

/// Single-stream Selective-ACK reliable transport endpoint over encrypted Noise-UDP datagrams.
///
/// Messages are framed internally with `[u32 BE len][body]`, fragmented into `<= 1080B` chunks,
/// delivered strictly in order, and retransmitted via 64-bit SACK + adaptive RTO.
pub struct ReliableStreamEndpoint {
    pub stream_id: u8,
    max_msg_len: usize,
    next_tx_seq: u32,
    last_tx_seq: u32,
    highest_cum_ack: u32,
    tx_queue: VecDeque<RelDataFrame>,
    inflight: BTreeMap<u32, SentChunk>,
    next_rx_seq: u32,
    last_in_order_rx_seq: u32,
    rx_reorder: BTreeMap<u32, RelDataFrame>,
    rx_partial: Vec<u8>,
    rx_msg_expected: Option<usize>,
    ready_msgs: VecDeque<Vec<u8>>,
    srtt: Duration,
    ack_dirty: bool,
    last_rx_loss_permille: u16,
}

impl ReliableStreamEndpoint {
    pub fn new(stream_id: u8) -> Self {
        Self::with_max_msg_len(stream_id, MAX_WIRE_RECORD_LEN)
    }

    pub fn with_max_msg_len(stream_id: u8, max_msg_len: usize) -> Self {
        Self {
            stream_id,
            max_msg_len: max_msg_len.max(MAX_DIRECTORY_WIRE_MSG_LEN),
            next_tx_seq: 1,
            last_tx_seq: 0,
            highest_cum_ack: 0,
            tx_queue: VecDeque::new(),
            inflight: BTreeMap::new(),
            next_rx_seq: 1,
            last_in_order_rx_seq: 0,
            rx_reorder: BTreeMap::new(),
            rx_partial: Vec::new(),
            rx_msg_expected: None,
            ready_msgs: VecDeque::new(),
            srtt: REL_DEFAULT_SRTT,
            ack_dirty: false,
            last_rx_loss_permille: 0,
        }
    }

    /// Drops unsent queued chunks and rewinds `next_tx_seq` to the first discarded chunk,
    /// preserving strict sequence continuity for already-sent/inflight chunks across `close_media()`.
    pub fn flush_unsent_tx_queue(&mut self) {
        if let Some(first_unsent) = self.tx_queue.front().map(|f| f.seq) {
            self.tx_queue.clear();
            self.next_tx_seq = first_unsent;
            if first_unsent == 1 && self.inflight.is_empty() && self.highest_cum_ack == 0 {
                self.last_tx_seq = 0;
            } else {
                self.last_tx_seq = prev_nonzero_seq(first_unsent);
            }
        }
    }

    /// Discards any completely reassembled inbound messages waiting to be popped.
    pub fn clear_ready_msgs(&mut self) {
        self.ready_msgs.clear();
    }

    /// Pushes a previously popped inbound message back to the front (for consumer backpressure).
    pub fn push_front_message(&mut self, msg: Vec<u8>) {
        self.ready_msgs.push_front(msg);
    }

    /// Returns `true` when at least one inbound message is waiting for delivery.
    pub fn has_ready_messages(&self) -> bool {
        !self.ready_msgs.is_empty()
    }

    pub fn last_queued_seq(&self) -> u32 {
        self.last_tx_seq
    }

    pub fn cum_acked_seq(&self) -> u32 {
        self.highest_cum_ack
    }

    pub fn set_initial_rtt(&mut self, rtt: Duration) {
        self.srtt = rtt.clamp(Duration::from_millis(30), Duration::from_millis(1500));
    }

    pub fn rto(&self) -> Duration {
        self.srtt.mul_f32(2.0).clamp(REL_MIN_RTO, REL_MAX_RTO)
    }

    pub fn peer_rx_loss_permille(&self) -> u16 {
        self.last_rx_loss_permille
    }

    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    pub fn queued_chunks(&self) -> usize {
        self.tx_queue.len()
    }

    pub fn queue_message(&mut self, msg: &[u8]) -> Result<(), ProtoError> {
        if msg.len() > self.max_msg_len {
            return Err(ProtoError::OversizedPayload {
                len: msg.len(),
                max: self.max_msg_len,
            });
        }
        let len_u32 = u32::try_from(msg.len()).map_err(|_| ProtoError::OversizedPayload {
            len: msg.len(),
            max: self.max_msg_len,
        })?;
        let total_chunks = (4 + msg.len()).div_ceil(NOISE_REL_MAX_CHUNK_BYTES);
        if self.tx_queue.len().saturating_add(total_chunks) > MAX_REL_TX_QUEUE_CHUNKS {
            return Err(ProtoError::InvalidPayload(
                "reliable stream tx queue full".into(),
            ));
        }
        let mut framed = Vec::with_capacity(4 + msg.len());
        framed.extend_from_slice(&len_u32.to_be_bytes());
        framed.extend_from_slice(msg);

        for (idx, chunk) in framed.chunks(NOISE_REL_MAX_CHUNK_BYTES).enumerate() {
            let seq = self.next_tx_seq;
            self.last_tx_seq = seq;
            self.next_tx_seq = self.next_tx_seq.wrapping_add(1);
            if self.next_tx_seq == 0 {
                self.next_tx_seq = 1;
            }
            self.tx_queue.push_back(RelDataFrame {
                stream_id: self.stream_id,
                seq,
                msg_start: idx == 0,
                msg_end: idx + 1 == total_chunks,
                payload: chunk.to_vec(),
            });
        }
        Ok(())
    }

    /// Drains pending new chunks (within `REL_SEND_WINDOW`) and returns encoded `REL_DATA` payloads.
    pub fn drain_send_packets(&mut self, now: Instant, max_packets: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while out.len() < max_packets && self.inflight.len() < REL_SEND_WINDOW {
            let Some(frame) = self.tx_queue.pop_front() else {
                break;
            };
            let seq = frame.seq;
            let wire = frame.encode();
            out.push(wire.clone());
            self.inflight.insert(
                seq,
                SentChunk {
                    wire,
                    first_sent: now,
                    last_sent: now,
                    retransmits: 0,
                    higher_sacks: 0,
                },
            );
        }
        out
    }

    /// Returns encoded `REL_DATA` payloads for chunks whose adaptive RTO has elapsed.
    pub fn collect_retransmits(&mut self, now: Instant, max_packets: usize) -> Vec<Vec<u8>> {
        let rto = self.rto();
        let mut out = Vec::new();
        for chunk in self.inflight.values_mut() {
            if out.len() >= max_packets {
                break;
            }
            let wait = if chunk.retransmits == 0 {
                rto
            } else {
                (rto * (1u32 << chunk.retransmits.min(3))).min(REL_MAX_RTO)
            };
            if now.saturating_duration_since(chunk.last_sent) >= wait {
                chunk.last_sent = now;
                chunk.retransmits = chunk.retransmits.saturating_add(1);
                out.push(chunk.wire.clone());
            }
        }
        out
    }

    /// Processes an incoming `REL_ACK`, updates SRTT & peer loss, and returns any fast-retransmit packets.
    pub fn on_ack(&mut self, ack: RelAckFrame, now: Instant) -> Vec<Vec<u8>> {
        if ack.stream_id != self.stream_id {
            return Vec::new();
        }
        self.last_rx_loss_permille = ack.rx_loss_permille;
        if ack.cum_ack != 0
            && (self.highest_cum_ack == 0 || seq_after(ack.cum_ack, self.highest_cum_ack))
        {
            self.highest_cum_ack = ack.cum_ack;
        }

        let mut acked_seqs = Vec::new();
        for &seq in self.inflight.keys() {
            let cum_ok = ack.cum_ack != 0 && seq_after_or_eq(ack.cum_ack, seq);
            let sack_ok = if ack.cum_ack == 0 {
                let offset = seq.saturating_sub(1);
                seq != 0 && offset < 64 && (ack.sack_bits & (1u64 << offset)) != 0
            } else if let Some(dist) = seq_dist(seq, ack.cum_ack) {
                let offset = dist - 1;
                offset < 64 && (ack.sack_bits & (1u64 << offset)) != 0
            } else {
                false
            };
            if cum_ok || sack_ok {
                acked_seqs.push(seq);
            }
        }

        for &seq in &acked_seqs {
            if let Some(sent) = self.inflight.remove(&seq) {
                if sent.retransmits == 0 {
                    let sample = now.saturating_duration_since(sent.first_sent);
                    if !sample.is_zero() {
                        let next_ms = (self.srtt.as_millis() as u64 * 7
                            + sample.as_millis() as u64)
                            / 8;
                        self.srtt = Duration::from_millis(next_ms.clamp(20, 2000));
                    }
                }
            }
        }

        let mut fast_rtx = Vec::new();
        if !acked_seqs.is_empty() {
            let min_gap = Duration::from_millis(35);
            for (&seq, chunk) in self.inflight.iter_mut() {
                let newly_above = acked_seqs
                    .iter()
                    .filter(|&&a| seq_after(a, seq))
                    .count()
                    .min(u8::MAX as usize) as u8;
                if newly_above > 0 {
                    chunk.higher_sacks = chunk.higher_sacks.saturating_add(newly_above);
                    if chunk.higher_sacks >= REL_FAST_RTX_SACK_GAPS
                        && now.saturating_duration_since(chunk.last_sent) >= min_gap
                    {
                        chunk.higher_sacks = 0;
                        chunk.last_sent = now;
                        chunk.retransmits = chunk.retransmits.saturating_add(1);
                        fast_rtx.push(chunk.wire.clone());
                    }
                }
            }
        }
        fast_rtx
    }

    /// Processes an incoming `REL_DATA` chunk, buffers out-of-order chunks, and reassembles complete messages.
    pub fn on_data(&mut self, frame: RelDataFrame) -> Result<(), ProtoError> {
        if frame.stream_id != self.stream_id {
            return Ok(());
        }
        self.ack_dirty = true;
        if frame.seq == 0 {
            return Ok(());
        }
        if self.last_in_order_rx_seq != 0 && seq_after_or_eq(self.last_in_order_rx_seq, frame.seq) {
            return Ok(());
        }
        if frame.seq == self.next_rx_seq {
            self.consume_in_order(frame)?;
            while let Some(next_frame) = self.rx_reorder.remove(&self.next_rx_seq) {
                self.consume_in_order(next_frame)?;
            }
        } else if self.rx_reorder.len() < REL_MAX_REORDER_BUF {
            self.rx_reorder.entry(frame.seq).or_insert(frame);
        }
        Ok(())
    }

    fn consume_in_order(&mut self, frame: RelDataFrame) -> Result<(), ProtoError> {
        self.last_in_order_rx_seq = frame.seq;
        self.next_rx_seq = self.next_rx_seq.wrapping_add(1);
        if self.next_rx_seq == 0 {
            self.next_rx_seq = 1;
        }
        if frame.msg_start && !self.rx_partial.is_empty() {
            self.rx_partial.clear();
            self.rx_msg_expected = None;
        }
        if self.rx_partial.len().saturating_add(frame.payload.len()) > self.max_msg_len + 4 {
            self.rx_partial.clear();
            self.rx_msg_expected = None;
            return Err(ProtoError::OversizedPayload {
                len: frame.payload.len(),
                max: self.max_msg_len,
            });
        }
        self.rx_partial.extend_from_slice(&frame.payload);
        if self.rx_msg_expected.is_none() && self.rx_partial.len() >= 4 {
            let expected = u32::from_be_bytes(self.rx_partial[0..4].try_into().unwrap()) as usize;
            if expected > self.max_msg_len {
                self.rx_partial.clear();
                self.rx_msg_expected = None;
                return Err(ProtoError::OversizedPayload {
                    len: expected,
                    max: self.max_msg_len,
                });
            }
            self.rx_msg_expected = Some(expected);
        }
        if let Some(expected) = self.rx_msg_expected {
            if self.rx_partial.len() >= 4 + expected {
                let msg = self.rx_partial[4..4 + expected].to_vec();
                self.rx_partial.clear();
                self.rx_msg_expected = None;
                self.ready_msgs.push_back(msg);
            }
        }
        Ok(())
    }

    pub fn pop_message(&mut self) -> Option<Vec<u8>> {
        self.ready_msgs.pop_front()
    }

    pub fn take_ack_if_dirty(&mut self, rx_loss_permille: u16) -> Option<RelAckFrame> {
        if !self.ack_dirty {
            return None;
        }
        self.ack_dirty = false;
        let cum_ack = self.last_in_order_rx_seq;
        let mut sack_bits = 0u64;
        for &seq in self.rx_reorder.keys() {
            let off_opt = if cum_ack == 0 {
                seq.checked_sub(1)
            } else {
                seq_dist(seq, cum_ack).map(|d| d - 1)
            };
            if let Some(off) = off_opt {
                if off < 64 {
                    sack_bits |= 1u64 << off;
                }
            }
        }
        Some(RelAckFrame {
            stream_id: self.stream_id,
            cum_ack,
            sack_bits,
            rx_loss_permille,
        })
    }
}

/// Zeroizes a 32-byte key buffer explicitly on drop (for callers holding raw `[u8; 32]` secrets).
pub fn zeroize_key(key: &mut [u8; 32]) {
    key.zeroize();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_ikpsk2_0rtt_roundtrip_and_security_gates() {
        let (srv_priv, srv_pub) = generate_noise_static_keypair();
        assert_eq!(noise_pub_from_priv(&srv_priv), srv_pub);
        let psk = derive_psk_bytes("super-secret-jp-token");
        let wrong_psk = derive_psk_bytes("wrong-token");
        let mut cache = NoiseInitReplayCache::new();
        let now_inst = Instant::now();
        let now_ms = 1_700_000_000_000u64;

        let (pending, init_pkt) =
            initiate_0rtt(&srv_pub, &psk, 42, now_ms, b"DIR:{\"action\":\"list_hosts\"}").unwrap();
        assert!(init_pkt.len() <= NOISE_UDP_MAX_PACKET_BYTES);

        // Wrong PSK silently rejected before DH.
        assert!(accept_0rtt(&srv_priv, &srv_pub, &wrong_psk, &mut cache, &init_pkt, now_ms, now_inst).is_none());

        // Tampered header silently rejected.
        let mut tampered = init_pkt.clone();
        tampered[6] ^= 0x55;
        assert!(accept_0rtt(&srv_priv, &srv_pub, &psk, &mut cache, &tampered, now_ms, now_inst).is_none());

        // Stale timestamp (>30s) silently rejected and must not poison replay cache.
        assert!(
            accept_0rtt(&srv_priv, &srv_pub, &psk, &mut cache, &init_pkt, now_ms + 31_000, now_inst)
                .is_none()
        );

        // Valid 0-RTT accepted with early payload intact.
        let accepted = accept_0rtt(&srv_priv, &srv_pub, &psk, &mut cache, &init_pkt, now_ms + 500, now_inst)
            .expect("valid 0-RTT accepted");
        assert_eq!(accepted.early_payload, b"DIR:{\"action\":\"list_hosts\"}");

        // Replaying identical 0-RTT init rejected silently.
        assert!(
            accept_0rtt(&srv_priv, &srv_pub, &psk, &mut cache, &init_pkt, now_ms + 600, now_inst)
                .is_none()
        );

        let resp_pkt = accepted.encode_init_resp(now_ms + 501, b"{\"ok\":true}").unwrap();
        let (c_keys, srv_ts, early_resp) = pending.complete_handshake(&resp_pkt).unwrap();
        assert_eq!(srv_ts, now_ms + 501);
        assert_eq!(early_resp, b"{\"ok\":true}");

        let s_keys = accepted.into_session_keys();
        let mut client_cipher = NoiseDataCipher::new(c_keys);
        let mut server_cipher = NoiseDataCipher::new(s_keys);

        let p1 = client_cipher.encrypt_packet(NOISE_INNER_REL_DATA, b"hello").unwrap();
        let p2 = client_cipher.encrypt_packet(NOISE_INNER_MEDIA_DGRAM, b"frame2").unwrap();
        // Out-of-order within 256 window succeeds!
        let (t2, b2) = server_cipher.decrypt_packet(&p2, now_inst).unwrap();
        assert_eq!((t2, b2.as_slice()), (NOISE_INNER_MEDIA_DGRAM, b"frame2".as_slice()));
        let (t1, b1) = server_cipher.decrypt_packet(&p1, now_inst).unwrap();
        assert_eq!((t1, b1.as_slice()), (NOISE_INNER_REL_DATA, b"hello".as_slice()));
        // Replay rejected!
        assert!(matches!(
            server_cipher.decrypt_packet(&p1, now_inst),
            Err(ProtoError::ReplayNonce { .. })
        ));

        let sp = server_cipher.encrypt_packet(NOISE_INNER_KEEPALIVE, b"").unwrap();
        let (st, sb) = client_cipher.decrypt_packet(&sp, now_inst).unwrap();
        assert_eq!((st, sb.as_slice()), (NOISE_INNER_KEEPALIVE, b"".as_slice()));
    }

    #[test]
    fn adaptive_fec_and_loss_tracker_behave_accurately() {
        let mut sel = AdaptiveFecSelector::new(FecMode::Auto);
        let t0 = Instant::now();
        // Zero-loss P-frame starts at 0% overhead; high-redundancy (IDR/audio) stays >= 15%.
        assert_eq!(sel.select_parity_pct(0, false, t0), 0);
        assert_eq!(sel.select_parity_pct(0, true, t0), 15);
        // 0.3% (3 permille) loss ramps to 15% (normal) or 25% (high).
        assert_eq!(sel.select_parity_pct(3, false, t0 + Duration::from_secs(1)), 15);
        assert_eq!(sel.select_parity_pct(3, true, t0 + Duration::from_secs(1)), 25);
        // 2.5% (25 permille) loss ramps to 25%.
        assert_eq!(sel.select_parity_pct(25, false, t0 + Duration::from_secs(2)), 25);
        // Hold-down keeps FEC alive for 10s before dropping back to 0% on P-frames.
        assert_eq!(sel.select_parity_pct(0, false, t0 + Duration::from_secs(9)), 25);
        assert_eq!(sel.select_parity_pct(0, false, t0 + Duration::from_secs(13)), 0);
        assert_eq!(sel.select_parity_pct(0, true, t0 + Duration::from_secs(13)), 15);

        // Explicit packet loss signal immediately escalates Auto mode to >= 20%.
        sel.record_packet_loss(t0 + Duration::from_secs(14));
        assert_eq!(sel.select_parity_pct(0, false, t0 + Duration::from_secs(14)), 20);
        assert_eq!(sel.select_parity_pct(0, true, t0 + Duration::from_secs(14)), 20);
        assert_eq!(sel.select_parity_pct(0, false, t0 + Duration::from_secs(25)), 0);

        sel.set_mode(FecMode::Always);
        assert_eq!(sel.select_parity_pct(0, false, t0), 15);
        assert_eq!(sel.select_parity_pct(0, true, t0), 25);
        sel.set_mode(FecMode::Off);
        assert_eq!(sel.select_parity_pct(500, true, t0), 0);

        let mut tracker = RxLossTracker::default();
        for n in [1u64, 2, 4, 5, 6, 8, 9, 10] {
            tracker.record(n, t0);
        }
        // Expected 1..=10 (10 pkts), received 8 -> 200 permille (20%) loss.
        assert_eq!(tracker.loss_permille(t0 + Duration::from_millis(1200)), 200);
        // Window boundary loss: prev max was 10, next window receives 14..=20 (3 dropped across boundary).
        let t1 = t0 + Duration::from_millis(1300);
        for n in 14u64..=20 {
            tracker.record(n, t1);
        }
        assert_eq!(tracker.loss_permille(t1 + Duration::from_millis(1100)), 300);
    }

    #[test]
    fn sliding_nonce_window_supports_1024_packets_and_tracks_stream_seqs() {
        let mut win = SlidingNonceWindow::default();
        win.mark_seen(1);
        win.mark_seen(1000);
        assert!(!win.is_duplicate(500), "nonce within 1024 window must be accepted");
        win.mark_seen(500);
        assert!(win.is_duplicate(500), "replayed nonce must be rejected");
        assert!(!win.is_duplicate(2), "nonce 998 behind highest must still be accepted");
        win.mark_seen(1025);
        assert!(win.is_duplicate(1), "nonce >= 1024 behind highest must be rejected");

        let mut tx = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        let mut rx = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        assert_eq!(tx.last_queued_seq(), 0);
        assert_eq!(tx.cum_acked_seq(), 0);
        tx.queue_message(&[7u8; 2500]).unwrap();
        let last_seq = tx.last_queued_seq();
        assert_eq!(last_seq, 3);
        let now = Instant::now();
        for raw in tx.drain_send_packets(now, 8) {
            rx.on_data(RelDataFrame::decode(&raw).unwrap()).unwrap();
        }
        let ack = rx.take_ack_if_dirty(0).unwrap();
        tx.on_ack(ack, now);
        assert_eq!(tx.cum_acked_seq(), last_seq);
    }

    #[test]
    fn reliable_stream_reassembles_256kib_under_loss_and_reorder() {
        let mut sender = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
        let mut receiver = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i * 37 + 13) as u8).collect();
        sender.queue_message(&payload).unwrap();

        let mut now = Instant::now();
        let mut pkt_idx = 0usize;
        let mut received = None;
        for _tick in 0..400 {
            let mut batch = sender.drain_send_packets(now, 32);
            batch.extend(sender.collect_retransmits(now, 32));
            // Drop every 5th initial send deterministically and reverse every pair to reorder.
            batch.reverse();
            for raw in batch {
                pkt_idx += 1;
                if pkt_idx.is_multiple_of(5) {
                    continue;
                }
                let frame = RelDataFrame::decode(&raw).unwrap();
                receiver.on_data(frame).unwrap();
            }
            if let Some(ack) = receiver.take_ack_if_dirty(0) {
                let fast = sender.on_ack(ack, now);
                for raw in fast {
                    let frame = RelDataFrame::decode(&raw).unwrap();
                    receiver.on_data(frame).unwrap();
                }
            }
            if let Some(msg) = receiver.pop_message() {
                received = Some(msg);
                break;
            }
            now += Duration::from_millis(30);
        }
        assert_eq!(received.expect("256 KiB message reassembled"), payload);
    }

    #[test]
    fn noise_data_cipher_ring_matches_chacha20poly1305_wire_format() {
        let keys = NoiseSessionKeys {
            local_sid: 0x1122_3344,
            remote_sid: 0x5566_7788,
            tx_key: Zeroizing::new([0x42u8; 32]),
            rx_key: Zeroizing::new([0x24u8; 32]),
        };
        let mut ring_tx = NoiseDataCipher::new(keys.clone());
        let mut scratch = Vec::new();
        ring_tx
            .encrypt_packet_into(NOISE_INNER_REL_DATA, b"wire-compat-check", &mut scratch)
            .unwrap();

        // Cross-check wire bytes with pure-Rust chacha20poly1305 decryptor.
        let ref_cipher = ChaCha20Poly1305::new_from_slice(&*keys.tx_key).unwrap();
        let nonce = nonce96_from_u64(1);
        let pt = ref_cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &scratch[DATA_HEADER_LEN..],
                    aad: &scratch[..DATA_HEADER_LEN],
                },
            )
            .expect("ring ciphertext decrypts identically under chacha20poly1305");
        assert_eq!(pt[0], NOISE_INNER_REL_DATA);
        assert_eq!(&pt[1..], b"wire-compat-check");

        // Cross-check reverse direction in-place decryption.
        let mut ring_rx = NoiseDataCipher::new(keys.clone());
        let mut header = [0u8; DATA_HEADER_LEN];
        header[0] = NOISE_UDP_PKT_DATA;
        header[1..5].copy_from_slice(&keys.local_sid.to_be_bytes());
        header[5..13].copy_from_slice(&1u64.to_be_bytes());
        let rev_ref = ChaCha20Poly1305::new_from_slice(&*keys.rx_key).unwrap();
        let mut rev_pt = vec![NOISE_INNER_KEEPALIVE];
        rev_pt.extend_from_slice(&350u16.to_be_bytes());
        let ct = rev_ref
            .encrypt(
                Nonce::from_slice(&nonce96_from_u64(1)),
                Payload {
                    msg: &rev_pt,
                    aad: &header,
                },
            )
            .unwrap();
        let mut pkt = Vec::with_capacity(header.len() + ct.len());
        pkt.extend_from_slice(&header);
        pkt.extend_from_slice(&ct);
        let (inner, body) = ring_rx.decrypt_packet_in_place(&mut pkt, Instant::now()).unwrap();
        assert_eq!(inner, NOISE_INNER_KEEPALIVE);
        assert_eq!(body, &350u16.to_be_bytes());
        assert_eq!(ring_rx.highest_rx_nonce(), 1);
    }

    #[test]
    fn rx_loss_tracker_idle_resets_and_reorder_causes_no_false_loss() {
        let t0 = Instant::now();
        let mut tracker = RxLossTracker::default();
        // Window 1: drop nonces 3 and 7 out of 1..=10 -> 200 permille.
        for n in [1u64, 2, 4, 5, 6, 8, 9, 10] {
            tracker.record(n, t0);
        }
        let t1 = t0 + Duration::from_millis(1100);
        assert_eq!(tracker.loss_permille(t1), 200);

        // Window 2: late straggler nonce 7 from window 1 + clean nonces 11..=20 -> 0 permille.
        tracker.record(7, t1 + Duration::from_millis(50));
        for n in 11u64..=20 {
            tracker.record(n, t1 + Duration::from_millis(50));
        }
        let t2 = t1 + Duration::from_millis(1100);
        assert_eq!(tracker.loss_permille(t2), 0);

        // Induce loss again, then verify empty idle window resets loss back to 0.
        for n in [21u64, 22, 24, 25, 26, 28, 29, 30] {
            tracker.record(n, t2 + Duration::from_millis(10));
        }
        let t3 = t2 + Duration::from_millis(1100);
        assert_eq!(tracker.loss_permille(t3), 200);
        let t4 = t3 + Duration::from_millis(1100);
        assert_eq!(tracker.loss_permille(t4), 0);
    }

    #[test]
    fn reliable_stream_wraparound_sack_fast_rtx_and_flush_continuity() {
        let now = Instant::now();
        let mut tx = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        let mut rx = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
        // Position both endpoints right before u32::MAX -> 1 wraparound.
        tx.next_tx_seq = u32::MAX - 1;
        tx.last_tx_seq = u32::MAX - 2;
        tx.highest_cum_ack = u32::MAX - 2;
        rx.next_rx_seq = u32::MAX - 1;
        rx.last_in_order_rx_seq = u32::MAX - 2;

        // 4 chunks spanning seqs: u32::MAX-1, u32::MAX, 1, 2
        let msg = vec![0xABu8; NOISE_REL_MAX_CHUNK_BYTES * 3 + 100];
        tx.queue_message(&msg).unwrap();
        let pkts = tx.drain_send_packets(now, 8);
        assert_eq!(pkts.len(), 4);
        assert_eq!(tx.last_queued_seq(), 2);

        // Drop chunk 1 (seq u32::MAX), deliver seqs u32::MAX-1, 1, 2 out of order.
        rx.on_data(RelDataFrame::decode(&pkts[0]).unwrap()).unwrap();
        rx.on_data(RelDataFrame::decode(&pkts[2]).unwrap()).unwrap();
        rx.on_data(RelDataFrame::decode(&pkts[3]).unwrap()).unwrap();

        let ack = rx.take_ack_if_dirty(0).unwrap();
        assert_eq!(ack.cum_ack, u32::MAX - 1);
        // Coalesced ACK SACKs both seq 1 (dist 2 -> bit 1) and seq 2 (dist 3 -> bit 2).
        assert_eq!(ack.sack_bits, 0b110);
        // Single coalesced ACK triggers fast-retransmit for missing seq u32::MAX after min_gap.
        let fast = tx.on_ack(ack, now + Duration::from_millis(40));
        assert_eq!(fast.len(), 1);
        let rtx_frame = RelDataFrame::decode(&fast[0]).unwrap();
        assert_eq!(rtx_frame.seq, u32::MAX);
        rx.on_data(rtx_frame).unwrap();
        assert_eq!(rx.pop_message().as_deref(), Some(msg.as_slice()));
        let final_ack = rx.take_ack_if_dirty(0).unwrap();
        assert_eq!(final_ack.cum_ack, 2);
        tx.on_ack(final_ack, now + Duration::from_millis(50));
        assert_eq!(tx.cum_acked_seq(), 2);
        assert_eq!(tx.inflight_count(), 0);

        // Test flush_unsent_tx_queue rewinds seq cleanly without gaps.
        tx.queue_message(&vec![1u8; NOISE_REL_MAX_CHUNK_BYTES * 2]).unwrap();
        assert_eq!(tx.last_queued_seq(), 5);
        tx.flush_unsent_tx_queue();
        assert_eq!(tx.queued_chunks(), 0);
        assert_eq!(tx.last_queued_seq(), 2);
        tx.queue_message(b"after-reset").unwrap();
        let next_pkt = tx.drain_send_packets(now, 1);
        assert_eq!(RelDataFrame::decode(&next_pkt[0]).unwrap().seq, 3);

        // Test bounded tx_queue rejects overflow cleanly without partial enqueue.
        tx.flush_unsent_tx_queue();
        let huge_ok = vec![0u8; NOISE_REL_MAX_CHUNK_BYTES * 1500];
        tx.queue_message(&huge_ok).unwrap();
        let q_before = tx.queued_chunks();
        assert!(tx.queue_message(&huge_ok).is_err());
        assert_eq!(tx.queued_chunks(), q_before);
    }

    #[test]
    fn noise_init_replay_cache_o1_fifo_ttl_and_capacity() {
        let t0 = Instant::now();
        let mut cache = NoiseInitReplayCache::new();
        cache.max_entries = 4;
        for i in 1u8..=4 {
            cache.insert([i; 32], t0 + Duration::from_secs(u64::from(i)));
        }
        assert!(cache.contains(&[1; 32], t0 + Duration::from_secs(10)));
        // Inserting 5th unexpired entry evicts oldest FIFO entry ([1; 32]).
        cache.insert([5; 32], t0 + Duration::from_secs(10));
        assert!(!cache.contains(&[1; 32], t0 + Duration::from_secs(10)));
        assert!(cache.contains(&[2; 32], t0 + Duration::from_secs(10)));
        // Advance past TTL of [2; 32] (ts = t0+2, ttl = 65 -> expires after t0+67).
        assert!(!cache.contains(&[2; 32], t0 + Duration::from_secs(68)));
        assert!(cache.contains(&[5; 32], t0 + Duration::from_secs(68)));
    }
}
