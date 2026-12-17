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
use zeroize::{Zeroize, Zeroizing};

use crate::crypto::{derive_device_id, verify_ed25519, IdentityKeypair};
use crate::error::{AuthRejectCode, ProtoError};
use crate::frame::{PairRequest, PairResponse};
use crate::relay::{MAX_RELAY_TOKEN_LEN, MAX_ROOM_ID_LEN};
use crate::trust::{TrustStore, TrustedDevice};

type HmacSha256 = Hmac<Sha256>;

/// URI prefix for VPS relay endpoint configuration strings.
pub const RELAY_CONFIG_URI_PREFIX: &str = "rp-cfg://v1/";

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

/// Portable relay server connection config encoded in `rp-cfg://v1/...`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayEndpointConfig {
    pub wss_url: String,
    pub quic_addr: Option<String>,
    pub relay_token: String,
    pub tls_sha256: Option<[u8; 32]>,
    pub allow_insecure_local: bool,
}

impl RelayEndpointConfig {
    /// Validates URL scheme (`wss://`, or `ws://` only if `allow_insecure_local == true`) and token length.
    pub fn validate(&self) -> Result<(), ProtoError> {
        let valid_wss = self.wss_url.starts_with("wss://") && self.wss_url.len() > "wss://".len();
        let valid_ws = self.allow_insecure_local
            && self.wss_url.starts_with("ws://")
            && self.wss_url.len() > "ws://".len();
        if !valid_wss && !valid_ws {
            return Err(ProtoError::InvalidUri(format!(
                "invalid wss_url scheme (allow_insecure_local={}): {}",
                self.allow_insecure_local, self.wss_url
            )));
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

    /// Encodes this config into an `rp-cfg://v1/<base64url>` URI.
    pub fn to_uri(&self) -> Result<String, ProtoError> {
        self.validate()?;
        let bytes = postcard::to_allocvec(self)?;
        Ok(format!(
            "{RELAY_CONFIG_URI_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    /// Decodes and validates an `rp-cfg://v1/<base64url>` URI.
    pub fn from_uri(uri: &str) -> Result<Self, ProtoError> {
        let encoded = uri.trim().strip_prefix(RELAY_CONFIG_URI_PREFIX).ok_or_else(|| {
            ProtoError::InvalidUri(format!(
                "config URI must start with '{RELAY_CONFIG_URI_PREFIX}'"
            ))
        })?;
        if encoded.is_empty() {
            return Err(ProtoError::InvalidUri("empty config URI payload".into()));
        }
        let raw = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|e| ProtoError::InvalidUri(format!("invalid base64url: {e}")))?;
        let (cfg, rest) = postcard::take_from_bytes::<Self>(&raw)?;
        if !rest.is_empty() {
            return Err(ProtoError::InvalidUri(
                "trailing bytes inside config URI payload".into(),
            ));
        }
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
#[derive(Debug, Clone)]
pub struct PairingSession {
    pub room_id: String,
    pub pairing_code: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub failed_attempts: u8,
    pub consumed: bool,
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
    if let Some(existing) = trust_store.get(&req.client_device_id) {
        if existing.revoked {
            return reject("device is blocked by host".into());
        }
        if !bool::from(existing.client_id_pub.ct_eq(&req.client_id_pub)) {
            return reject("device_id already bound to a different client public key".into());
        }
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
