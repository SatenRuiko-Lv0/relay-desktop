use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::crypto::{derive_device_id, verify_ed25519, IdentityKeypair};
use crate::error::{AuthRejectCode, ProtoError};
use crate::frame::{PairRequest, PairResponse};
use crate::relay::{MAX_RELAY_TOKEN_LEN, MAX_ROOM_ID_LEN};
use crate::trust::{TrustStore, TrustedDevice};

type HmacSha256 = Hmac<Sha256>;

/// URI prefix for legacy VPS relay endpoint configuration strings (`postcard` encoded).
pub const RELAY_CONFIG_URI_PREFIX: &str = "rp-cfg://v1/";

/// URI prefix for address-independent Noise-IKpsk2 relay authentication keys (`S_pub || PSK`).
pub const RELAY_KEY_URI_PREFIX: &str = "rp-key://v1/";

/// URI prefix for combined Noise-UDP relay strings (`rp-udp://v1/<host:port>#<b64(S_pub||PSK)>`).
pub const RELAY_UDP_URI_PREFIX: &str = "rp-udp://v1/";

/// Default single-port UDP listen/dial port for `Noise-IKpsk2` relays.
pub const DEFAULT_RELAY_UDP_PORT: u16 = 9444;

/// URI prefix for combined pairing bundles.
pub const PAIRING_BUNDLE_URI_PREFIX: &str = "rp-pair://v1/";

/// Default pairing session time-to-live (5 minutes in milliseconds).
pub const DEFAULT_PAIRING_TTL_MS: u64 = 300_000;

/// Sentinel pairing code identifying personal-VPS auto-enrollment bundles (the actual
/// cryptographic proof and key derivation secret is derived via HKDF-SHA256 from `relay_token`,
/// NEVER from this public marker string).
pub const VPS_KEY_AUTO_PAIR_CODE: &str = "VPSKEY";

/// HKDF-SHA256 info domain tag for deriving the 32-byte VPS-key auto-enrollment secret from `relay_token`.
pub const VPS_AUTO_ENROLL_HKDF_INFO: &[u8] = b"relay-desktop-vps-auto-enroll-v1";

/// Maximum consecutive failed pairing attempts before lockout.
pub const MAX_PAIRING_FAILED_ATTEMPTS: u8 = 5;

const MAX_RELAY_URI_ENCODED_LEN: usize = 4096;
const MAX_PAIRING_URI_ENCODED_LEN: usize = 8192;

const PAIR_REQ_DOMAIN: &[u8] = b"RP_PAIR_REQ_V1";
const PAIR_REQ_SIG_DOMAIN: &[u8] = b"RP_PAIR_REQ_SIG_V1";
const PAIR_RESP_DOMAIN: &[u8] = b"RP_PAIR_RESP_V1";
const PAIR_RESP_SIG_DOMAIN: &[u8] = b"RP_PAIR_RESP_SIG_V1";
const PAIR_TRUST_INFO: &[u8] = b"rp-pair-trust-v1";
const PAIRING_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Derives the 32-byte personal-VPS auto-enrollment secret from `relay_token` via HKDF-SHA256.
/// Knowing only the public `VPS_KEY_AUTO_PAIR_CODE` string without `relay_token` can never pass
/// [`handle_vps_key_enroll`].
pub fn derive_vps_enroll_secret(relay_token: &str) -> Result<Zeroizing<[u8; 32]>, ProtoError> {
    if relay_token.trim().is_empty() {
        return Err(ProtoError::PairingError(
            "relay_token must not be empty for VPS key auto-enrollment".into(),
        ));
    }
    let hk = Hkdf::<Sha256>::new(Some(VPS_KEY_AUTO_PAIR_CODE.as_bytes()), relay_token.as_bytes());
    let mut secret = Zeroizing::new([0u8; 32]);
    hk.expand(VPS_AUTO_ENROLL_HKDF_INFO, &mut *secret)
        .map_err(|_| ProtoError::InvalidKeyOrDh)?;
    Ok(secret)
}

/// Address-independent authentication key for a single-port `Noise-IKpsk2` UDP relay.
///
/// Decoupled from domain/IP/port so users can edit or swap DNS domains freely on clients
/// without touching the VPS or re-issuing keys.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct RelayAccessKey {
    #[zeroize(skip)]
    pub server_noise_pub: [u8; 32],
    pub psk: [u8; 32],
}

impl fmt::Debug for RelayAccessKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayAccessKey")
            .field("server_noise_pub", &self.server_noise_pub)
            .field("psk", &"[REDACTED]")
            .finish()
    }
}

impl RelayAccessKey {
    pub fn to_key_uri(&self) -> String {
        let mut raw = [0u8; 64];
        raw[..32].copy_from_slice(&self.server_noise_pub);
        raw[32..].copy_from_slice(&self.psk);
        let out = format!("{RELAY_KEY_URI_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw));
        raw.zeroize();
        out
    }

    pub fn from_key_uri(uri: &str) -> Result<Self, ProtoError> {
        let trimmed = uri.trim();
        let encoded = trimmed.strip_prefix(RELAY_KEY_URI_PREFIX).ok_or_else(|| {
            ProtoError::InvalidUri(format!(
                "relay key must start with '{RELAY_KEY_URI_PREFIX}'"
            ))
        })?;
        Self::from_b64_payload(encoded)
    }

    fn from_b64_payload(encoded: &str) -> Result<Self, ProtoError> {
        let trimmed = encoded.trim();
        if trimmed.len() > 128 {
            return Err(ProtoError::OversizedPayload {
                len: trimmed.len(),
                max: 128,
            });
        }
        let mut raw = URL_SAFE_NO_PAD
            .decode(trimmed)
            .map_err(|e| ProtoError::InvalidUri(format!("invalid base64url relay key: {e}")))?;
        if raw.len() != 64 {
            let actual = raw.len();
            raw.zeroize();
            return Err(ProtoError::InvalidUri(format!(
                "relay key payload must be 64 bytes, got {actual}"
            )));
        }
        let mut server_noise_pub = [0u8; 32];
        let mut psk = [0u8; 32];
        server_noise_pub.copy_from_slice(&raw[..32]);
        psk.copy_from_slice(&raw[32..]);
        raw.zeroize();
        if bool::from(server_noise_pub.ct_eq(&[0u8; 32])) || bool::from(psk.ct_eq(&[0u8; 32])) {
            psk.zeroize();
            return Err(ProtoError::InvalidUri(
                "relay key public key and PSK must be non-zero".into(),
            ));
        }
        Ok(Self {
            server_noise_pub,
            psk,
        })
    }

    pub fn relay_token_hex(&self) -> String {
        hex::encode(self.psk)
    }
}

/// Normalizes a user-typed relay address/domain into canonical `host:port` or `[ipv6]:port`.
///
/// Accepts bare domains (`jp.example.com`), `domain:port`, IPv4, IPv6, `[ipv6]:port`, and
/// strips accidental `udp://` / `wss://` / `https://` prefixes or trailing paths.
pub fn normalize_relay_udp_addr(raw: &str) -> Result<String, ProtoError> {
    let mut s = raw.trim();
    for scheme in ["udp://", "wss://", "ws://", "https://", "http://"] {
        if let Some(rest) = s.strip_prefix(scheme) {
            s = rest;
            break;
        }
    }
    if let Some((before_slash, _)) = s.split_once('/') {
        s = before_slash;
    }
    if let Some((before_hash, _)) = s.split_once('#') {
        s = before_hash;
    }
    s = s.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return Err(ProtoError::InvalidUri(
            "中继域名/地址不能为空且不能包含空格".into(),
        ));
    }

    // Bracketed IPv6 literal: `[2001:db8::1]` or `[2001:db8::1]:9444`.
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| ProtoError::InvalidUri("IPv6 地址缺少右括号 ']'".into()))?;
        let ip: std::net::Ipv6Addr = host
            .parse()
            .map_err(|_| ProtoError::InvalidUri(format!("无效的 IPv6 地址: {host}")))?;
        let port = if tail.is_empty() {
            DEFAULT_RELAY_UDP_PORT
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| ProtoError::InvalidUri(format!("无效端口: {p_str}")))?
        } else {
            return Err(ProtoError::InvalidUri(format!("无效的 IPv6 端口后缀: {tail}")));
        };
        return Ok(format!("[{ip}]:{port}"));
    }

    // Unbracketed IPv6 literal (contains >= 2 colons).
    if s.matches(':').count() >= 2 {
        let ip: std::net::Ipv6Addr = s
            .parse()
            .map_err(|_| ProtoError::InvalidUri(format!("无效的 IPv6 地址: {s}")))?;
        return Ok(format!("[{ip}]:{DEFAULT_RELAY_UDP_PORT}"));
    }

    // Domain or IPv4 with optional `:port`.
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p_str)) => {
            let port = p_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| ProtoError::InvalidUri(format!("无效端口: {p_str}")))?;
            (h.trim(), port)
        }
        None => (s, DEFAULT_RELAY_UDP_PORT),
    };
    if host.is_empty() {
        return Err(ProtoError::InvalidUri("中继主机名不能为空".into()));
    }
    Ok(format!("{host}:{port}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LegacyRelayEndpointConfig {
    pub wss_url: String,
    pub quic_addr: Option<String>,
    pub relay_token: String,
    pub tls_sha256: Option<[u8; 32]>,
    pub allow_insecure_local: bool,
}

/// Portable relay server connection config encoded in `rp-udp://v1/...` (Noise-IKpsk2 single-port UDP)
/// or legacy `rp-cfg://v1/...` (WSS/QUIC).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayEndpointConfig {
    pub wss_url: String,
    pub quic_addr: Option<String>,
    pub relay_token: String,
    pub tls_sha256: Option<[u8; 32]>,
    pub allow_insecure_local: bool,
    #[serde(default)]
    pub noise_pub: Option<[u8; 32]>,
}

impl fmt::Debug for RelayEndpointConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayEndpointConfig")
            .field("wss_url", &self.wss_url)
            .field("quic_addr", &self.quic_addr)
            .field("relay_token", &"[REDACTED]")
            .field("tls_sha256", &self.tls_sha256)
            .field("allow_insecure_local", &self.allow_insecure_local)
            .field("noise_pub", &self.noise_pub)
            .finish()
    }
}

impl RelayEndpointConfig {
    /// Returns `true` when this endpoint uses the single-port `Noise-IKpsk2` pure-UDP protocol.
    pub fn is_noise_udp(&self) -> bool {
        self.noise_pub.is_some()
    }

    /// Returns the canonical `host:port` (or `[ipv6]:port`) UDP relay address.
    pub fn udp_addr(&self) -> Option<String> {
        if let Some(ref q) = self.quic_addr {
            if !q.trim().is_empty() {
                return Some(q.trim().to_owned());
            }
        }
        self.wss_url
            .strip_prefix("udp://")
            .map(|s| s.split('/').next().unwrap_or(s).to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Constructs a decoupled `Noise-IKpsk2` UDP endpoint from an `rp-key://v1/...` key and any
    /// user-editable domain/IP (`host` or `host:port`).
    pub fn from_key_and_addr(key_uri: &str, addr: &str) -> Result<Self, ProtoError> {
        let key = RelayAccessKey::from_key_uri(key_uri)?;
        let normalized = normalize_relay_udp_addr(addr)?;
        let cfg = Self {
            wss_url: format!("udp://{normalized}"),
            quic_addr: Some(normalized),
            relay_token: key.relay_token_hex(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: Some(key.server_noise_pub),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Replaces the endpoint host/domain (and optional port) without touching the authentication key.
    pub fn with_addr(&self, new_addr: &str) -> Result<Self, ProtoError> {
        let normalized = normalize_relay_udp_addr(new_addr)?;
        let mut next = self.clone();
        if self.is_noise_udp() {
            next.wss_url = format!("udp://{normalized}");
            next.quic_addr = Some(normalized);
        } else {
            let path = self
                .wss_url
                .split_once("://")
                .and_then(|(_, rest)| rest.find('/').map(|idx| &rest[idx..]))
                .unwrap_or("/v1/connect");
            let scheme = if self.wss_url.starts_with("ws://") {
                "ws"
            } else {
                "wss"
            };
            next.wss_url = format!("{scheme}://{normalized}{path}");
            next.quic_addr = Some(normalized);
        }
        next.validate()?;
        Ok(next)
    }

    /// Encodes the address-independent `rp-key://v1/...` key URI if this is a Noise-UDP endpoint.
    pub fn to_key_uri(&self) -> Result<String, ProtoError> {
        let pub_key = self
            .noise_pub
            .ok_or_else(|| ProtoError::InvalidUri("not a Noise-UDP endpoint".into()))?;
        let psk = crate::noise_udp::derive_psk_bytes(&self.relay_token);
        Ok(RelayAccessKey {
            server_noise_pub: pub_key,
            psk,
        }
        .to_key_uri())
    }

    /// Encodes a combined `rp-udp://v1/<host:port>#<b64(S_pub||PSK)>` URI.
    pub fn to_udp_uri(&self) -> Result<String, ProtoError> {
        let addr = self
            .udp_addr()
            .ok_or_else(|| ProtoError::InvalidUri("missing UDP relay address".into()))?;
        let key_uri = self.to_key_uri()?;
        let b64 = key_uri
            .strip_prefix(RELAY_KEY_URI_PREFIX)
            .ok_or_else(|| ProtoError::InvalidUri("invalid key uri".into()))?;
        Ok(format!("{RELAY_UDP_URI_PREFIX}{addr}#{b64}"))
    }

    /// Decodes a combined `rp-udp://v1/<host:port>#<b64(S_pub||PSK)>` URI.
    pub fn from_udp_uri(uri: &str) -> Result<Self, ProtoError> {
        let rest = uri.trim().strip_prefix(RELAY_UDP_URI_PREFIX).ok_or_else(|| {
            ProtoError::InvalidUri(format!(
                "UDP config URI must start with '{RELAY_UDP_URI_PREFIX}'"
            ))
        })?;
        let (raw_addr, b64_key) = rest
            .split_once('#')
            .ok_or_else(|| ProtoError::InvalidUri("rp-udp:// URI missing '#<key>'".into()))?;
        let key = RelayAccessKey::from_b64_payload(b64_key)?;
        let normalized = normalize_relay_udp_addr(raw_addr)?;
        let cfg = Self {
            wss_url: format!("udp://{normalized}"),
            quic_addr: Some(normalized),
            relay_token: key.relay_token_hex(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: Some(key.server_noise_pub),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates URL scheme (`udp://` for Noise-UDP, `wss://`, or `ws://` if `allow_insecure_local == true`)
    /// and token length.
    pub fn validate(&self) -> Result<(), ProtoError> {
        let valid_udp = self.noise_pub.is_some()
            && self.wss_url.starts_with("udp://")
            && self.wss_url.len() > "udp://".len();
        let valid_wss = self.wss_url.starts_with("wss://") && self.wss_url.len() > "wss://".len();
        let valid_ws = self.allow_insecure_local
            && self.wss_url.starts_with("ws://")
            && self.wss_url.len() > "ws://".len();
        if !valid_udp && !valid_wss && !valid_ws {
            return Err(ProtoError::InvalidUri(format!(
                "invalid wss_url scheme (allow_insecure_local={}): {}",
                self.allow_insecure_local, self.wss_url
            )));
        }
        if let Some(pub_key) = self.noise_pub {
            if bool::from(pub_key.ct_eq(&[0u8; 32])) {
                return Err(ProtoError::InvalidUri(
                    "noise_pub must be non-zero".into(),
                ));
            }
        }
        if let Some(quic) = &self.quic_addr {
            if quic.trim().is_empty() {
                return Err(ProtoError::InvalidUri(
                    "quic_addr must not be empty when present".into(),
                ));
            }
        }
        if self.relay_token.len() > MAX_RELAY_TOKEN_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.relay_token.len(),
                max: MAX_RELAY_TOKEN_LEN,
            });
        }
        Ok(())
    }

    /// Encodes this config into `rp-udp://v1/...` (for Noise-UDP) or legacy `rp-cfg://v1/...`.
    pub fn to_uri(&self) -> Result<String, ProtoError> {
        self.validate()?;
        if self.is_noise_udp() {
            return self.to_udp_uri();
        }
        let legacy = LegacyRelayEndpointConfig {
            wss_url: self.wss_url.clone(),
            quic_addr: self.quic_addr.clone(),
            relay_token: self.relay_token.clone(),
            tls_sha256: self.tls_sha256,
            allow_insecure_local: self.allow_insecure_local,
        };
        let bytes = postcard::to_allocvec(&legacy)?;
        Ok(format!(
            "{RELAY_CONFIG_URI_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    /// Decodes and validates either `rp-udp://v1/...` or legacy `rp-cfg://v1/...`.
    pub fn from_uri(uri: &str) -> Result<Self, ProtoError> {
        let trimmed = uri.trim();
        if trimmed.starts_with(RELAY_UDP_URI_PREFIX) {
            return Self::from_udp_uri(trimmed);
        }
        let encoded = trimmed.strip_prefix(RELAY_CONFIG_URI_PREFIX).ok_or_else(|| {
            ProtoError::InvalidUri(format!(
                "config URI must start with '{RELAY_UDP_URI_PREFIX}' or '{RELAY_CONFIG_URI_PREFIX}'"
            ))
        })?;
        if encoded.is_empty() {
            return Err(ProtoError::InvalidUri("empty config URI payload".into()));
        }
        if encoded.len() > MAX_RELAY_URI_ENCODED_LEN {
            return Err(ProtoError::OversizedPayload {
                len: encoded.len(),
                max: MAX_RELAY_URI_ENCODED_LEN,
            });
        }
        let raw = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|e| ProtoError::InvalidUri(format!("invalid base64url: {e}")))?;
        let (legacy, rest) = postcard::take_from_bytes::<LegacyRelayEndpointConfig>(&raw)?;
        if !rest.is_empty() {
            return Err(ProtoError::InvalidUri(
                "trailing bytes inside config URI payload".into(),
            ));
        }
        let cfg = Self {
            wss_url: legacy.wss_url,
            quic_addr: legacy.quic_addr,
            relay_token: legacy.relay_token,
            tls_sha256: legacy.tls_sha256,
            allow_insecure_local: legacy.allow_insecure_local,
            noise_pub: None,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

/// Combined first-time pairing bundle encoded in `rp-pair://v1/...`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingBundle {
    pub room_id: String,
    pub pairing_code: String,
    pub host_id_pub: [u8; 32],
    pub relay_config: RelayEndpointConfig,
}

impl PairingBundle {
    /// Validates `room_id`, `pairing_code` (`[A-Z0-9]{6,8}`), and `relay_config`.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.room_id.is_empty() || self.room_id.len() > MAX_ROOM_ID_LEN {
            return Err(ProtoError::InvalidUri(format!(
                "room_id len {} must be in 1..={MAX_ROOM_ID_LEN}",
                self.room_id.len()
            )));
        }
        validate_pairing_code(&self.pairing_code)?;
        self.relay_config.validate()
    }

    /// Encodes this bundle into an `rp-pair://v1/<base64url>` URI.
    pub fn to_uri(&self) -> Result<String, ProtoError> {
        self.validate()?;
        let bytes = postcard::to_allocvec(self)?;
        Ok(format!(
            "{PAIRING_BUNDLE_URI_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    /// Decodes and validates an `rp-pair://v1/<base64url>` URI.
    pub fn from_uri(uri: &str) -> Result<Self, ProtoError> {
        let encoded = uri.trim().strip_prefix(PAIRING_BUNDLE_URI_PREFIX).ok_or_else(|| {
            ProtoError::InvalidUri(format!(
                "pairing URI must start with '{PAIRING_BUNDLE_URI_PREFIX}'"
            ))
        })?;
        if encoded.is_empty() {
            return Err(ProtoError::InvalidUri("empty pairing URI payload".into()));
        }
        if encoded.len() > MAX_PAIRING_URI_ENCODED_LEN {
            return Err(ProtoError::OversizedPayload {
                len: encoded.len(),
                max: MAX_PAIRING_URI_ENCODED_LEN,
            });
        }
        let raw = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|e| ProtoError::InvalidUri(format!("invalid base64url: {e}")))?;
        let (bundle, rest) = postcard::take_from_bytes::<Self>(&raw)?;
        if !rest.is_empty() {
            return Err(ProtoError::InvalidUri(
                "trailing bytes inside pairing URI payload".into(),
            ));
        }
        bundle.validate()?;
        Ok(bundle)
    }
}

/// Validates that `code` consists of 6..=8 uppercase ASCII alphanumeric characters (`[A-Z0-9]`).
pub fn validate_pairing_code(code: &str) -> Result<(), ProtoError> {
    let bytes = code.as_bytes();
    if !(6..=8).contains(&bytes.len())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(ProtoError::PairingError(
            "pairing_code must match [A-Z0-9]{6,8}".into(),
        ));
    }
    Ok(())
}

/// Generates a random 8-character uppercase alphanumeric pairing code.
pub fn generate_pairing_code() -> String {
    let mut rnd = [0u8; 8];
    OsRng.fill_bytes(&mut rnd);
    rnd.iter()
        .map(|b| PAIRING_ALPHABET[(*b as usize) % PAIRING_ALPHABET.len()] as char)
        .collect()
}

fn compute_pair_proof_c(
    pair_secret: &[u8],
    room_id: &str,
    client_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    nonce_c: &[u8; 32],
) -> [u8; 32] {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(pair_secret).expect("HMAC accepts any key size");
    mac.update(PAIR_REQ_DOMAIN);
    mac.update(room_id.as_bytes());
    mac.update(client_id_pub);
    mac.update(e_c_pub);
    mac.update(nonce_c);
    mac.finalize().into_bytes().into()
}

fn verify_pair_proof_c(
    pair_secret: &[u8],
    room_id: &str,
    client_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    proof_c: &[u8; 32],
) -> bool {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(pair_secret).expect("HMAC accepts any key size");
    mac.update(PAIR_REQ_DOMAIN);
    mac.update(room_id.as_bytes());
    mac.update(client_id_pub);
    mac.update(e_c_pub);
    mac.update(nonce_c);
    mac.verify_slice(proof_c).is_ok()
}

#[allow(clippy::too_many_arguments)]
fn build_pair_request_sign_msg(
    room_id: &str,
    client_device_id: &str,
    client_id_pub: &[u8; 32],
    device_name: &str,
    e_c_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    proof_c: &[u8; 32],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(
        PAIR_REQ_SIG_DOMAIN.len()
            + 4
            + room_id.len()
            + 4
            + client_device_id.len()
            + 4
            + device_name.len()
            + 32 * 4,
    );
    msg.extend_from_slice(PAIR_REQ_SIG_DOMAIN);
    msg.extend_from_slice(&(room_id.len() as u32).to_be_bytes());
    msg.extend_from_slice(room_id.as_bytes());
    msg.extend_from_slice(&(client_device_id.len() as u32).to_be_bytes());
    msg.extend_from_slice(client_device_id.as_bytes());
    msg.extend_from_slice(client_id_pub);
    msg.extend_from_slice(&(device_name.len() as u32).to_be_bytes());
    msg.extend_from_slice(device_name.as_bytes());
    msg.extend_from_slice(e_c_pub);
    msg.extend_from_slice(nonce_c);
    msg.extend_from_slice(proof_c);
    msg
}

#[allow(clippy::too_many_arguments)]
fn build_pair_response_sign_msg(
    room_id: &str,
    client_id_pub: &[u8; 32],
    host_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    e_h_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    nonce_h: &[u8; 32],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(PAIR_RESP_SIG_DOMAIN.len() + 4 + room_id.len() + 32 * 6);
    msg.extend_from_slice(PAIR_RESP_SIG_DOMAIN);
    msg.extend_from_slice(&(room_id.len() as u32).to_be_bytes());
    msg.extend_from_slice(room_id.as_bytes());
    msg.extend_from_slice(client_id_pub);
    msg.extend_from_slice(host_id_pub);
    msg.extend_from_slice(e_c_pub);
    msg.extend_from_slice(e_h_pub);
    msg.extend_from_slice(nonce_c);
    msg.extend_from_slice(nonce_h);
    msg
}

fn derive_pair_trust_secret(
    shared: &[u8; 32],
    pair_secret: &[u8],
    nonce_c: &[u8; 32],
    nonce_h: &[u8; 32],
) -> Result<[u8; 32], ProtoError> {
    if bool::from(shared.ct_eq(&[0u8; 32])) {
        return Err(ProtoError::InvalidKeyOrDh);
    }
    let mut ikm = Vec::with_capacity(32 + pair_secret.len());
    ikm.extend_from_slice(shared);
    ikm.extend_from_slice(pair_secret);

    let mut salt = [0u8; 64];
    salt[0..32].copy_from_slice(nonce_c);
    salt[32..64].copy_from_slice(nonce_h);

    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut trust_secret = [0u8; 32];
    let res = hk.expand(PAIR_TRUST_INFO, &mut trust_secret);
    ikm.zeroize();
    salt.zeroize();
    res.map_err(|_| ProtoError::InvalidKeyOrDh)?;
    Ok(trust_secret)
}

#[allow(clippy::too_many_arguments)]
fn compute_pair_proof_h(
    trust_secret: &[u8; 32],
    room_id: &str,
    host_id_pub: &[u8; 32],
    client_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    e_h_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    nonce_h: &[u8; 32],
) -> [u8; 32] {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(trust_secret).expect("HMAC accepts any key size");
    mac.update(PAIR_RESP_DOMAIN);
    mac.update(room_id.as_bytes());
    mac.update(host_id_pub);
    mac.update(client_id_pub);
    mac.update(e_c_pub);
    mac.update(e_h_pub);
    mac.update(nonce_c);
    mac.update(nonce_h);
    mac.finalize().into_bytes().into()
}

/// Host-side short-lived, single-use, brute-force-limited pairing session.
#[derive(Clone)]
pub struct PairingSession {
    pub room_id: String,
    pub pairing_code: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub failed_attempts: u8,
    pub consumed: bool,
}

impl fmt::Debug for PairingSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingSession")
            .field("room_id", &self.room_id)
            .field("pairing_code", &"[REDACTED]")
            .field("created_at_ms", &self.created_at_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("failed_attempts", &self.failed_attempts)
            .field("consumed", &self.consumed)
            .finish()
    }
}

impl PairingSession {
    /// Creates a pairing session with an explicit `pairing_code` (`[A-Z0-9]{6,8}`) and 5-min TTL.
    pub fn new(room_id: String, pairing_code: String, now_ms: u64) -> Result<Self, ProtoError> {
        if room_id.is_empty() || room_id.len() > MAX_ROOM_ID_LEN {
            return Err(ProtoError::PairingError(format!(
                "room_id len {} must be in 1..={MAX_ROOM_ID_LEN}",
                room_id.len()
            )));
        }
        validate_pairing_code(&pairing_code)?;
        Ok(Self {
            room_id,
            pairing_code,
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(DEFAULT_PAIRING_TTL_MS),
            failed_attempts: 0,
            consumed: false,
        })
    }

    /// Creates a pairing session with a freshly generated 8-character pairing code.
    pub fn new_random(room_id: String, now_ms: u64) -> Result<Self, ProtoError> {
        Self::new(room_id, generate_pairing_code(), now_ms)
    }

    /// Returns `true` if the session is unconsumed, unexpired, and below the failure limit.
    pub const fn is_active(&self, now_ms: u64) -> bool {
        !self.consumed
            && now_ms <= self.expires_at_ms
            && self.failed_attempts < MAX_PAIRING_FAILED_ATTEMPTS
    }

    /// Processes an incoming `PairRequest`, updating attempt/consumption state and `TrustStore`.
    pub fn handle_request(
        &mut self,
        host_identity: &IdentityKeypair,
        req: &PairRequest,
        now_ms: u64,
        paired_at_sec: u64,
        trust_store: &mut TrustStore,
    ) -> PairResponse {
        let host_id_pub = host_identity.public_bytes();
        let reject = |reason: String| PairResponse {
            accepted: false,
            host_id_pub,
            e_h_pub: [0u8; 32],
            nonce_h: [0u8; 32],
            proof_h: [0u8; 32],
            sig_h: [0u8; 64],
            reject_reason: Some(reason),
        };

        if self.consumed {
            return reject("pairing session already consumed".into());
        }
        if now_ms > self.expires_at_ms {
            return reject("pairing session expired".into());
        }
        if self.failed_attempts >= MAX_PAIRING_FAILED_ATTEMPTS {
            return reject("pairing session locked due to too many failed attempts".into());
        }

        if let Err(err) = req.validate() {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            return reject(err.to_string());
        }

        if derive_device_id(&req.client_id_pub) != req.client_device_id {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            return reject("client_device_id mismatch".into());
        }

        let req_sign_msg = build_pair_request_sign_msg(
            &self.room_id,
            &req.client_device_id,
            &req.client_id_pub,
            &req.device_name,
            &req.e_c_pub,
            &req.nonce_c,
            &req.proof_c,
        );
        if verify_ed25519(&req.client_id_pub, &req_sign_msg, &req.sig_c).is_err() {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            return reject("invalid PairRequest Ed25519 signature".into());
        }

        if !verify_pair_proof_c(
            self.pairing_code.as_bytes(),
            &self.room_id,
            &req.client_id_pub,
            &req.e_c_pub,
            &req.nonce_c,
            &req.proof_c,
        ) {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            return reject("invalid pairing code proof".into());
        }

        if let Some(existing) = trust_store.get(&req.client_device_id) {
            if existing.revoked {
                self.failed_attempts = self.failed_attempts.saturating_add(1);
                return reject("device is blocked by host".into());
            }
            if !bool::from(existing.client_id_pub.ct_eq(&req.client_id_pub)) {
                self.failed_attempts = self.failed_attempts.saturating_add(1);
                return reject("device_id already bound to a different client public key".into());
            }
        }

        let e_h_priv = EphemeralSecret::random_from_rng(OsRng);
        let e_h_pub = X25519PublicKey::from(&e_h_priv).to_bytes();
        let mut nonce_h = [0u8; 32];
        OsRng.fill_bytes(&mut nonce_h);

        let shared = e_h_priv.diffie_hellman(&X25519PublicKey::from(req.e_c_pub));
        let trust_secret = match derive_pair_trust_secret(
            shared.as_bytes(),
            self.pairing_code.as_bytes(),
            &req.nonce_c,
            &nonce_h,
        ) {
            Ok(s) => s,
            Err(_) => {
                self.failed_attempts = self.failed_attempts.saturating_add(1);
                return reject("degenerate ephemeral X25519 key".into());
            }
        };

        let proof_h = compute_pair_proof_h(
            &trust_secret,
            &self.room_id,
            &host_id_pub,
            &req.client_id_pub,
            &req.e_c_pub,
            &e_h_pub,
            &req.nonce_c,
            &nonce_h,
        );
        let resp_sign_msg = build_pair_response_sign_msg(
            &self.room_id,
            &req.client_id_pub,
            &host_id_pub,
            &req.e_c_pub,
            &e_h_pub,
            &req.nonce_c,
            &nonce_h,
        );
        let sig_h = host_identity.sign(&resp_sign_msg);

        if let Err(code) = trust_store.enroll_verified(TrustedDevice {
            device_id: req.client_device_id.clone(),
            client_id_pub: req.client_id_pub,
            trust_secret,
            device_name: req.device_name.clone(),
            paired_at: paired_at_sec,
            revoked: false,
        }) {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            return reject(match code {
                AuthRejectCode::DeviceRevoked => "device is blocked by host".into(),
                _ => "device_id already bound to a different client public key".into(),
            });
        }
        self.consumed = true;

        PairResponse {
            accepted: true,
            host_id_pub,
            e_h_pub,
            nonce_h,
            proof_h,
            sig_h,
            reject_reason: None,
        }
    }
}

/// Processes a non-expiring personal-VPS direct enrollment `PairRequest` authenticated with
/// an HKDF-SHA256 secret derived from `relay_token` (NOT the public `"VPSKEY"` literal).
///
/// Requires a valid client Ed25519 signature (`sig_c`), signs `PairResponse.sig_h` with
/// `host_identity`, and refuses to overwrite revoked devices or devices bound to a different
/// `client_id_pub`.
pub fn handle_vps_key_enroll(
    room_id: &str,
    relay_token: &str,
    host_identity: &IdentityKeypair,
    req: &PairRequest,
    paired_at_sec: u64,
    trust_store: &mut TrustStore,
) -> PairResponse {
    let host_id_pub = host_identity.public_bytes();
    let reject = |reason: String| PairResponse {
        accepted: false,
        host_id_pub,
        e_h_pub: [0u8; 32],
        nonce_h: [0u8; 32],
        proof_h: [0u8; 32],
        sig_h: [0u8; 64],
        reject_reason: Some(reason),
    };

    let Ok(vps_secret) = derive_vps_enroll_secret(relay_token) else {
        return reject("VPS key enrollment requires non-empty relay_token".into());
    };

    if let Err(err) = req.validate() {
        return reject(err.to_string());
    }
    if derive_device_id(&req.client_id_pub) != req.client_device_id {
        return reject("client_device_id mismatch".into());
    }
    let req_sign_msg = build_pair_request_sign_msg(
        room_id,
        &req.client_device_id,
        &req.client_id_pub,
        &req.device_name,
        &req.e_c_pub,
        &req.nonce_c,
        &req.proof_c,
    );
    if verify_ed25519(&req.client_id_pub, &req_sign_msg, &req.sig_c).is_err() {
        return reject("invalid PairRequest Ed25519 signature".into());
    }
    if !verify_pair_proof_c(
        &*vps_secret,
        room_id,
        &req.client_id_pub,
        &req.e_c_pub,
        &req.nonce_c,
        &req.proof_c,
    ) {
        return reject("invalid VPS key enrollment proof".into());
    }
    if let Some(existing) = trust_store.get(&req.client_device_id) {
        if existing.revoked {
            return reject("device is blocked by host".into());
        }
        if !bool::from(existing.client_id_pub.ct_eq(&req.client_id_pub)) {
            return reject("device_id already bound to a different client public key".into());
        }
    }

    let e_h_priv = EphemeralSecret::random_from_rng(OsRng);
    let e_h_pub = X25519PublicKey::from(&e_h_priv).to_bytes();
    let mut nonce_h = [0u8; 32];
    OsRng.fill_bytes(&mut nonce_h);

    let shared = e_h_priv.diffie_hellman(&X25519PublicKey::from(req.e_c_pub));
    let trust_secret = match derive_pair_trust_secret(
        shared.as_bytes(),
        &*vps_secret,
        &req.nonce_c,
        &nonce_h,
    ) {
        Ok(s) => s,
        Err(_) => return reject("degenerate ephemeral X25519 key".into()),
    };

    let proof_h = compute_pair_proof_h(
        &trust_secret,
        room_id,
        &host_id_pub,
        &req.client_id_pub,
        &req.e_c_pub,
        &e_h_pub,
        &req.nonce_c,
        &nonce_h,
    );
    let resp_sign_msg = build_pair_response_sign_msg(
        room_id,
        &req.client_id_pub,
        &host_id_pub,
        &req.e_c_pub,
        &e_h_pub,
        &req.nonce_c,
        &nonce_h,
    );
    let sig_h = host_identity.sign(&resp_sign_msg);

    if let Err(code) = trust_store.enroll_verified(TrustedDevice {
        device_id: req.client_device_id.clone(),
        client_id_pub: req.client_id_pub,
        trust_secret,
        device_name: req.device_name.clone(),
        paired_at: paired_at_sec,
        revoked: false,
    }) {
        return reject(match code {
            AuthRejectCode::DeviceRevoked => "device is blocked by host".into(),
            _ => "device_id already bound to a different client public key".into(),
        });
    }

    PairResponse {
        accepted: true,
        host_id_pub,
        e_h_pub,
        nonce_h,
        proof_h,
        sig_h,
        reject_reason: None,
    }
}

/// Client-side state for first-time pairing (`PAIR_REQUEST` -> `PAIR_RESPONSE`).
pub struct ClientPairingHandshake {
    room_id: String,
    pair_secret: Zeroizing<Vec<u8>>,
    client_id_pub: [u8; 32],
    e_c_priv: EphemeralSecret,
    e_c_pub: [u8; 32],
    nonce_c: [u8; 32],
    pinned_host_pub: Option<[u8; 32]>,
}

impl ClientPairingHandshake {
    fn start_with_secret(
        identity: &IdentityKeypair,
        room_id: String,
        device_name: String,
        pair_secret: Zeroizing<Vec<u8>>,
        pinned_host_pub: Option<[u8; 32]>,
    ) -> Result<(Self, PairRequest), ProtoError> {
        if room_id.is_empty() || room_id.len() > MAX_ROOM_ID_LEN {
            return Err(ProtoError::PairingError(format!(
                "room_id len {} must be in 1..={MAX_ROOM_ID_LEN}",
                room_id.len()
            )));
        }

        let e_c_priv = EphemeralSecret::random_from_rng(OsRng);
        let e_c_pub = X25519PublicKey::from(&e_c_priv).to_bytes();
        let mut nonce_c = [0u8; 32];
        OsRng.fill_bytes(&mut nonce_c);

        let client_id_pub = identity.public_bytes();
        let client_device_id = derive_device_id(&client_id_pub);
        let proof_c = compute_pair_proof_c(
            &pair_secret,
            &room_id,
            &client_id_pub,
            &e_c_pub,
            &nonce_c,
        );
        let req_sign_msg = build_pair_request_sign_msg(
            &room_id,
            &client_device_id,
            &client_id_pub,
            &device_name,
            &e_c_pub,
            &nonce_c,
            &proof_c,
        );
        let sig_c = identity.sign(&req_sign_msg);

        let req = PairRequest {
            client_device_id,
            client_id_pub,
            device_name,
            e_c_pub,
            nonce_c,
            proof_c,
            sig_c,
        };
        req.validate()?;

        let state = Self {
            room_id,
            pair_secret,
            client_id_pub,
            e_c_priv,
            e_c_pub,
            nonce_c,
            pinned_host_pub,
        };
        Ok((state, req))
    }

    /// Initiates client pairing with a one-time pairing code (`[A-Z0-9]{6,8}`),
    /// generating an ephemeral X25519 key + nonce and Ed25519-signed `PairRequest`.
    pub fn start(
        identity: &IdentityKeypair,
        room_id: String,
        device_name: String,
        pairing_code: &str,
        pinned_host_pub: Option<[u8; 32]>,
    ) -> Result<(Self, PairRequest), ProtoError> {
        validate_pairing_code(pairing_code)?;
        Self::start_with_secret(
            identity,
            room_id,
            device_name,
            Zeroizing::new(pairing_code.as_bytes().to_vec()),
            pinned_host_pub,
        )
    }

    /// Initiates personal-VPS auto-enrollment using the HKDF-SHA256 secret derived from `relay_token`.
    pub fn start_vps_enroll(
        identity: &IdentityKeypair,
        room_id: String,
        device_name: String,
        relay_token: &str,
        pinned_host_pub: Option<[u8; 32]>,
    ) -> Result<(Self, PairRequest), ProtoError> {
        let secret = derive_vps_enroll_secret(relay_token)?;
        Self::start_with_secret(
            identity,
            room_id,
            device_name,
            Zeroizing::new(secret.to_vec()),
            pinned_host_pub,
        )
    }

    /// Completes pairing from `PairResponse`, strictly verifying the host's Ed25519 signature
    /// (`sig_h`) and HMAC `proof_h`, and returning the derived `[u8; 32]` `trust_secret`.
    pub fn finish(self, resp: &PairResponse) -> Result<[u8; 32], ProtoError> {
        resp.validate()?;
        if !resp.accepted {
            return Err(ProtoError::PairingError(
                resp.reject_reason
                    .clone()
                    .unwrap_or_else(|| "pairing rejected by host".into()),
            ));
        }
        if let Some(expected_host) = self.pinned_host_pub {
            if !bool::from(expected_host.ct_eq(&resp.host_id_pub)) {
                return Err(ProtoError::PairingError(
                    "host_id_pub mismatch during pairing".into(),
                ));
            }
        }

        let verify_host_pub = self.pinned_host_pub.unwrap_or(resp.host_id_pub);
        let resp_sign_msg = build_pair_response_sign_msg(
            &self.room_id,
            &self.client_id_pub,
            &resp.host_id_pub,
            &self.e_c_pub,
            &resp.e_h_pub,
            &self.nonce_c,
            &resp.nonce_h,
        );
        verify_ed25519(&verify_host_pub, &resp_sign_msg, &resp.sig_h)?;

        let shared = self
            .e_c_priv
            .diffie_hellman(&X25519PublicKey::from(resp.e_h_pub));
        let trust_secret = derive_pair_trust_secret(
            shared.as_bytes(),
            &self.pair_secret,
            &self.nonce_c,
            &resp.nonce_h,
        )?;

        let expected_proof_h = compute_pair_proof_h(
            &trust_secret,
            &self.room_id,
            &resp.host_id_pub,
            &self.client_id_pub,
            &self.e_c_pub,
            &resp.e_h_pub,
            &self.nonce_c,
            &resp.nonce_h,
        );
        if !bool::from(expected_proof_h.ct_eq(&resp.proof_h)) {
            return Err(ProtoError::PairingError(
                "host PairResponse proof verification failed".into(),
            ));
        }

        Ok(trust_secret)
    }
}

#[cfg(test)]
mod decoupled_key_tests {
    use super::*;

    #[test]
    fn normalize_relay_udp_addr_handles_domains_ipv4_ipv6_and_strips_schemes() {
        assert_eq!(
            normalize_relay_udp_addr("jp.example.com").unwrap(),
            "jp.example.com:9444"
        );
        assert_eq!(
            normalize_relay_udp_addr("udp://jp.example.com:12345/path#frag").unwrap(),
            "jp.example.com:12345"
        );
        assert_eq!(
            normalize_relay_udp_addr("wss://relay.example.com:8443/v1/connect").unwrap(),
            "relay.example.com:8443"
        );
        assert_eq!(
            normalize_relay_udp_addr("203.0.113.9").unwrap(),
            "203.0.113.9:9444"
        );
        assert_eq!(
            normalize_relay_udp_addr("2001:db8::1").unwrap(),
            "[2001:db8::1]:9444"
        );
        assert_eq!(
            normalize_relay_udp_addr("[2001:db8::1]:7777").unwrap(),
            "[2001:db8::1]:7777"
        );
        assert!(normalize_relay_udp_addr("").is_err());
        assert!(normalize_relay_udp_addr("bad host:9444").is_err());
        assert!(normalize_relay_udp_addr("jp.example.com:0").is_err());
    }

    #[test]
    fn decoupled_key_udp_uri_domain_swap_and_legacy_rp_cfg_roundtrip() {
        let (_priv_k, pub_k) = crate::noise_udp::generate_noise_static_keypair();
        let key = RelayAccessKey {
            server_noise_pub: pub_k,
            psk: [0x42u8; 32],
        };
        let key_uri = key.to_key_uri();
        assert!(key_uri.starts_with(RELAY_KEY_URI_PREFIX));
        assert_eq!(RelayAccessKey::from_key_uri(&key_uri).unwrap(), key);

        let ep = RelayEndpointConfig::from_key_and_addr(&key_uri, "jp1.example.com").unwrap();
        assert!(ep.is_noise_udp());
        assert_eq!(ep.udp_addr().as_deref(), Some("jp1.example.com:9444"));
        assert_eq!(ep.to_key_uri().unwrap(), key_uri);

        let combined = ep.to_uri().unwrap();
        assert!(combined.starts_with(RELAY_UDP_URI_PREFIX));
        assert_eq!(RelayEndpointConfig::from_uri(&combined).unwrap(), ep);

        // Domain swap preserves key verbatim.
        let swapped = ep.with_addr("jp2.example.com:9555").unwrap();
        assert_eq!(swapped.udp_addr().as_deref(), Some("jp2.example.com:9555"));
        assert_eq!(swapped.to_key_uri().unwrap(), key_uri);

        // Legacy rp-cfg://v1/ postcard format decodes cleanly with noise_pub: None.
        let legacy = LegacyRelayEndpointConfig {
            wss_url: "wss://legacy.example.com:9443/v1/connect".into(),
            quic_addr: Some("legacy.example.com:9444".into()),
            relay_token: "legacy-tok".into(),
            tls_sha256: Some([0xABu8; 32]),
            allow_insecure_local: false,
        };
        let legacy_uri = format!(
            "{RELAY_CONFIG_URI_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(postcard::to_allocvec(&legacy).unwrap())
        );
        let decoded = RelayEndpointConfig::from_uri(&legacy_uri).unwrap();
        assert!(!decoded.is_noise_udp());
        assert_eq!(decoded.wss_url, legacy.wss_url);
        assert_eq!(decoded.to_uri().unwrap(), legacy_uri);
    }

    #[test]
    fn secret_debug_redaction_oracle_order_and_uri_len_cap() {
        let key = RelayAccessKey {
            server_noise_pub: [0x11; 32],
            psk: [0x99; 32],
        };
        assert!(!format!("{key:?}").contains("153"));
        assert!(format!("{key:?}").contains("[REDACTED]"));

        let ep = RelayEndpointConfig {
            wss_url: "wss://relay.example.com/v1/connect".into(),
            quic_addr: Some("relay.example.com:9444".into()),
            relay_token: "super-secret-relay-token".into(),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: None,
        };
        assert!(!format!("{ep:?}").contains("super-secret-relay-token"));
        assert!(format!("{ep:?}").contains("[REDACTED]"));

        let session = PairingSession::new("room-1".into(), "ABCD1234".into(), 0).unwrap();
        assert!(!format!("{session:?}").contains("ABCD1234"));
        assert!(format!("{session:?}").contains("[REDACTED]"));

        let dev = TrustedDevice {
            device_id: "dev-1".into(),
            client_id_pub: [0x22; 32],
            trust_secret: [0x88; 32],
            device_name: "phone".into(),
            paired_at: 1,
            revoked: true,
        };
        assert!(format!("{dev:?}").contains("[REDACTED]"));

        // Oversized URI rejected before base64 decode.
        let huge = format!("{RELAY_CONFIG_URI_PREFIX}{}", "A".repeat(MAX_RELAY_URI_ENCODED_LEN + 1));
        assert!(matches!(
            RelayEndpointConfig::from_uri(&huge),
            Err(ProtoError::OversizedPayload { .. })
        ));
        let huge_pair = format!("{PAIRING_BUNDLE_URI_PREFIX}{}", "A".repeat(MAX_PAIRING_URI_ENCODED_LEN + 1));
        assert!(matches!(
            PairingBundle::from_uri(&huge_pair),
            Err(ProtoError::OversizedPayload { .. })
        ));
        let huge_key = format!("{RELAY_KEY_URI_PREFIX}{}", "A".repeat(129));
        assert!(matches!(
            RelayAccessKey::from_key_uri(&huge_key),
            Err(ProtoError::OversizedPayload { .. })
        ));

        // VPS enroll rejects bad proof identically for revoked and unknown devices (no oracle).
        let host_id = IdentityKeypair::generate();
        let client_id = IdentityKeypair::generate();
        let mut store = TrustStore::new();
        let c_dev_id = derive_device_id(&client_id.public_bytes());
        store.upsert(TrustedDevice {
            device_id: c_dev_id.clone(),
            client_id_pub: client_id.public_bytes(),
            trust_secret: [0x55; 32],
            device_name: "revoked-phone".into(),
            paired_at: 1,
            revoked: true,
        });
        let (_, bad_req) = ClientPairingHandshake::start_vps_enroll(
            &client_id,
            "room-1".into(),
            "revoked-phone".into(),
            "wrong-token",
            None,
        )
        .unwrap();
        let resp_revoked = handle_vps_key_enroll("room-1", "real-token", &host_id, &bad_req, 2, &mut store);
        assert!(!resp_revoked.accepted);
        assert_eq!(resp_revoked.reject_reason.as_deref(), Some("invalid VPS key enrollment proof"));
    }
}
