use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::aead::{preferred_cipher_suite, CipherSuite, SessionKeys};
use crate::error::{AuthRejectCode, ProtoError};
use crate::frame::{AuthChallenge, AuthConfirm, AuthHello, AuthReject, ClientCapabilities};
use crate::trust::TrustStore;

type HmacSha256 = Hmac<Sha256>;

const AUTH_E2EE_INFO: &[u8] = b"rp-e2ee-v1";
const AUTH_HELLO_DOMAIN: &[u8] = b"AUTH_HELLO";
const AUTH_CHALLENGE_SIG_DOMAIN: &[u8] = b"RP_AUTH_CHAL_SIG_V1";
const AUTH_TRANSCRIPT_DOMAIN: &[u8] = b"RP_AUTH_V1";
const AUTH_CONFIRM_LABEL: &[u8] = b"CONFIRM";

/// Persistent Ed25519 device identity keypair.
#[derive(Clone)]
pub struct IdentityKeypair {
    signing_key: SigningKey,
}

impl std::fmt::Debug for IdentityKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityKeypair")
            .field("device_id", &self.device_id())
            .field("public_bytes", &hex::encode(self.public_bytes()))
            .finish()
    }
}

impl IdentityKeypair {
    /// Generates a fresh random Ed25519 identity keypair using OS CSPRNG.
    pub fn generate() -> Self {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        let signing_key = SigningKey::from_bytes(&secret);
        secret.zeroize();
        Self { signing_key }
    }

    /// Reconstructs an identity keypair from its 32-byte Ed25519 secret seed.
    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        let signing_key = SigningKey::from_bytes(&secret);
        Self { signing_key }
    }

    /// Exports the 32-byte Ed25519 secret seed.
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    /// Returns the 32-byte Ed25519 public key.
    pub fn public_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// Returns the canonical 16-char lowercase hex device ID (`hex(sha256(pub)[0..8])`).
    pub fn device_id(&self) -> String {
        derive_device_id(&self.public_bytes())
    }

    /// Signs `msg` with this Ed25519 signing key.
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.signing_key.sign(msg).to_bytes()
    }
}

/// Derives the canonical 16-char lowercase hex `device_id` from a 32-byte Ed25519 public key.
pub fn derive_device_id(pub_key: &[u8; 32]) -> String {
    let digest = Sha256::digest(pub_key);
    hex::encode(&digest[0..8])
}

/// Strictly verifies an Ed25519 signature.
pub fn verify_ed25519(pub_key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> Result<(), ProtoError> {
    let vk = VerifyingKey::from_bytes(pub_key).map_err(|_| ProtoError::InvalidKeyOrDh)?;
    let signature = Signature::from_bytes(sig);
    vk.verify_strict(msg, &signature)
        .map_err(|_| ProtoError::InvalidSignature)
}

fn build_auth_hello_sign_msg(e_c_pub: &[u8; 32], nonce_c: &[u8; 32], room_id: &str) -> Vec<u8> {
    let mut msg =
        Vec::with_capacity(AUTH_HELLO_DOMAIN.len() + 32 + 32 + room_id.len());
    msg.extend_from_slice(AUTH_HELLO_DOMAIN);
    msg.extend_from_slice(e_c_pub);
    msg.extend_from_slice(nonce_c);
    msg.extend_from_slice(room_id.as_bytes());
    msg
}

#[allow(clippy::too_many_arguments)]
fn build_auth_challenge_sign_msg(
    room_id: &str,
    client_id_pub: &[u8; 32],
    host_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    e_h_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    nonce_h: &[u8; 32],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(AUTH_CHALLENGE_SIG_DOMAIN.len() + 4 + room_id.len() + 32 * 6);
    msg.extend_from_slice(AUTH_CHALLENGE_SIG_DOMAIN);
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

#[allow(clippy::too_many_arguments)]
fn compute_auth_transcript(
    room_id: &str,
    client_device_id: &str,
    client_id_pub: &[u8; 32],
    host_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    e_h_pub: &[u8; 32],
    nonce_h: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(AUTH_TRANSCRIPT_DOMAIN);
    hasher.update((room_id.len() as u32).to_be_bytes());
    hasher.update(room_id.as_bytes());
    hasher.update((client_device_id.len() as u32).to_be_bytes());
    hasher.update(client_device_id.as_bytes());
    hasher.update(client_id_pub);
    hasher.update(host_id_pub);
    hasher.update(e_c_pub);
    hasher.update(nonce_c);
    hasher.update(e_h_pub);
    hasher.update(nonce_h);
    hasher.finalize().into()
}

#[derive(Zeroize, ZeroizeOnDrop)]
struct DerivedAuthKeys {
    master: [u8; 32],
    session: SessionKeys,
}

fn derive_e2ee_keys(
    shared: &[u8; 32],
    trust_secret: &[u8; 32],
    nonce_c: &[u8; 32],
    nonce_h: &[u8; 32],
) -> Result<DerivedAuthKeys, ProtoError> {
    if bool::from(shared.ct_eq(&[0u8; 32])) {
        return Err(ProtoError::InvalidKeyOrDh);
    }
    let mut ikm = [0u8; 64];
    ikm[0..32].copy_from_slice(shared);
    ikm[32..64].copy_from_slice(trust_secret);

    let mut salt = [0u8; 64];
    salt[0..32].copy_from_slice(nonce_c);
    salt[32..64].copy_from_slice(nonce_h);

    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut okm160 = [0u8; 160];
    let expand_res = hk.expand(AUTH_E2EE_INFO, &mut okm160);
    ikm.zeroize();
    salt.zeroize();
    if expand_res.is_err() {
        okm160.zeroize();
        return Err(ProtoError::InvalidKeyOrDh);
    }

    let mut master = [0u8; 32];
    let mut k_h2c_ctrl = [0u8; 32];
    let mut k_c2h_ctrl = [0u8; 32];
    let mut k_h2c_media = [0u8; 32];
    let mut k_c2h_media = [0u8; 32];
    master.copy_from_slice(&okm160[0..32]);
    k_h2c_ctrl.copy_from_slice(&okm160[32..64]);
    k_c2h_ctrl.copy_from_slice(&okm160[64..96]);
    k_h2c_media.copy_from_slice(&okm160[96..128]);
    k_c2h_media.copy_from_slice(&okm160[128..160]);
    okm160.zeroize();

    Ok(DerivedAuthKeys {
        master,
        session: SessionKeys {
            k_h2c_ctrl,
            k_c2h_ctrl,
            k_h2c_media,
            k_c2h_media,
            cipher_suite: CipherSuite::ChaCha20Poly1305,
        },
    })
}

fn compute_hmac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key size");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn verify_hmac(key: &[u8; 32], parts: &[&[u8]], tag: &[u8; 32]) -> Result<(), ProtoError> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key size");
    for part in parts {
        mac.update(part);
    }
    mac.verify_slice(tag).map_err(|_| ProtoError::InvalidMac)
}

/// Client-side state for the 2-RTT E2EE authentication handshake.
pub struct ClientAuthHandshake {
    room_id: String,
    client_device_id: String,
    client_id_pub: [u8; 32],
    e_c_priv: EphemeralSecret,
    e_c_pub: [u8; 32],
    nonce_c: [u8; 32],
    pinned_host_pub: Option<[u8; 32]>,
    offered_aes256gcm: bool,
}

impl ClientAuthHandshake {
    /// Generates a fresh ephemeral X25519 keypair + 32B nonce and signs `AuthHello`.
    pub fn start(
        identity: &IdentityKeypair,
        room_id: String,
        capabilities: ClientCapabilities,
        pinned_host_pub: Option<[u8; 32]>,
    ) -> Result<(Self, AuthHello), ProtoError> {
        Self::start_with_preview(identity, room_id, capabilities, pinned_host_pub, false)
    }

    /// Generates a fresh ephemeral X25519 keypair + 32B nonce and signs `AuthHello`,
    /// tagging `FLAG_AUTH_HELLO_PREVIEW` out-of-band when `is_preview` is `true`.
    pub fn start_with_preview(
        identity: &IdentityKeypair,
        room_id: String,
        capabilities: ClientCapabilities,
        pinned_host_pub: Option<[u8; 32]>,
        is_preview: bool,
    ) -> Result<(Self, AuthHello), ProtoError> {
        capabilities.validate()?;
        let e_c_priv = EphemeralSecret::random_from_rng(OsRng);
        let e_c_pub = X25519PublicKey::from(&e_c_priv).to_bytes();
        let mut nonce_c = [0u8; 32];
        OsRng.fill_bytes(&mut nonce_c);

        let client_id_pub = identity.public_bytes();
        let client_device_id = derive_device_id(&client_id_pub);
        let sign_msg = build_auth_hello_sign_msg(&e_c_pub, &nonce_c, &room_id);
        let sig_c = identity.sign(&sign_msg);

        let offer_aes = preferred_cipher_suite() == CipherSuite::Aes256Gcm;
        let hello = AuthHello {
            client_device_id: client_device_id.clone(),
            client_id_pub,
            e_c_pub,
            nonce_c,
            capabilities,
            sig_c,
            is_preview,
            supports_aes256gcm: offer_aes,
        };

        let state = Self {
            room_id,
            client_device_id,
            client_id_pub,
            e_c_priv,
            e_c_pub,
            nonce_c,
            pinned_host_pub,
            offered_aes256gcm: offer_aes,
        };
        Ok((state, hello))
    }

    /// Processes `AuthChallenge`, verifies host identity and `mac_h`, and produces `(AuthConfirm, SessionKeys)`.
    pub fn process_challenge(
        self,
        challenge: &AuthChallenge,
        trust_secret: &[u8; 32],
    ) -> Result<(AuthConfirm, SessionKeys), ProtoError> {
        if let Some(expected_host) = self.pinned_host_pub {
            if !bool::from(expected_host.ct_eq(&challenge.host_id_pub)) {
                return Err(ProtoError::AuthRejected {
                    code: AuthRejectCode::InvalidSignature,
                    reason: "host public key mismatch".into(),
                });
            }
        }

        let verify_host_pub = self.pinned_host_pub.unwrap_or(challenge.host_id_pub);
        let host_sign_msg = build_auth_challenge_sign_msg(
            &self.room_id,
            &self.client_id_pub,
            &challenge.host_id_pub,
            &self.e_c_pub,
            &challenge.e_h_pub,
            &self.nonce_c,
            &challenge.nonce_h,
        );
        verify_ed25519(&verify_host_pub, &host_sign_msg, &challenge.sig_h)?;

        let host_e_pub = X25519PublicKey::from(challenge.e_h_pub);
        let shared = self.e_c_priv.diffie_hellman(&host_e_pub);
        let mut derived = derive_e2ee_keys(
            shared.as_bytes(),
            trust_secret,
            &self.nonce_c,
            &challenge.nonce_h,
        )?;
        derived.session.cipher_suite = if self.offered_aes256gcm && challenge.use_aes256gcm {
            CipherSuite::Aes256Gcm
        } else {
            CipherSuite::ChaCha20Poly1305
        };

        let transcript = compute_auth_transcript(
            &self.room_id,
            &self.client_device_id,
            &self.client_id_pub,
            &challenge.host_id_pub,
            &self.e_c_pub,
            &self.nonce_c,
            &challenge.e_h_pub,
            &challenge.nonce_h,
        );

        verify_hmac(&derived.master, &[&transcript], &challenge.mac_h)?;
        let mac_c = compute_hmac(&derived.master, &[&transcript, AUTH_CONFIRM_LABEL]);

        Ok((AuthConfirm { mac_c }, derived.session.clone()))
    }
}

/// Host-side pending state awaiting `AuthConfirm` after emitting `AuthChallenge`.
pub struct HostAuthHandshake {
    master: [u8; 32],
    transcript: [u8; 32],
    session_keys: SessionKeys,
    client_device_id: String,
}

impl Drop for HostAuthHandshake {
    fn drop(&mut self) {
        self.master.zeroize();
        self.transcript.zeroize();
    }
}

impl HostAuthHandshake {
    /// Returns the authenticated peer `device_id` once confirmed.
    pub fn client_device_id(&self) -> &str {
        &self.client_device_id
    }

    /// Validates `AuthHello` against `TrustStore`, checks Ed25519 signature, and generates `AuthChallenge`.
    /// On any verification or trust failure, returns `Err(AuthReject)` ready to send on wire.
    pub fn process_hello(
        host_identity: &IdentityKeypair,
        room_id: &str,
        trust_store: &TrustStore,
        hello: &AuthHello,
    ) -> Result<(Self, AuthChallenge), AuthReject> {
        if let Err(err) = hello.validate() {
            return Err(AuthReject {
                code: AuthRejectCode::ProtocolError,
                reason: err.to_string(),
            });
        }

        let expected_id = derive_device_id(&hello.client_id_pub);
        if expected_id != hello.client_device_id {
            return Err(AuthReject {
                code: AuthRejectCode::InvalidSignature,
                reason: "client_device_id does not match client_id_pub".into(),
            });
        }

        let trusted = match trust_store.lookup_active(&hello.client_device_id, &hello.client_id_pub)
        {
            Ok(rec) => rec,
            Err(code) => {
                let reason = match code {
                    AuthRejectCode::UnknownDevice => "device is not paired".to_owned(),
                    AuthRejectCode::DeviceRevoked => "device has been revoked".to_owned(),
                    AuthRejectCode::InvalidSignature => {
                        "device public key does not match trust store".to_owned()
                    }
                    _ => "trust verification failed".to_owned(),
                };
                return Err(AuthReject { code, reason });
            }
        };

        let sign_msg = build_auth_hello_sign_msg(&hello.e_c_pub, &hello.nonce_c, room_id);
        if verify_ed25519(&hello.client_id_pub, &sign_msg, &hello.sig_c).is_err() {
            return Err(AuthReject {
                code: AuthRejectCode::InvalidSignature,
                reason: "AuthHello Ed25519 signature verification failed".into(),
            });
        }

        let e_h_priv = EphemeralSecret::random_from_rng(OsRng);
        let e_h_pub = X25519PublicKey::from(&e_h_priv).to_bytes();
        let mut nonce_h = [0u8; 32];
        OsRng.fill_bytes(&mut nonce_h);

        let shared = e_h_priv.diffie_hellman(&X25519PublicKey::from(hello.e_c_pub));
        let mut derived = match derive_e2ee_keys(
            shared.as_bytes(),
            &trusted.trust_secret,
            &hello.nonce_c,
            &nonce_h,
        ) {
            Ok(d) => d,
            Err(_) => {
                return Err(AuthReject {
                    code: AuthRejectCode::ProtocolError,
                    reason: "invalid ephemeral X25519 public key".into(),
                });
            }
        };
        let use_aes = hello.supports_aes256gcm && preferred_cipher_suite() == CipherSuite::Aes256Gcm;
        derived.session.cipher_suite = if use_aes {
            CipherSuite::Aes256Gcm
        } else {
            CipherSuite::ChaCha20Poly1305
        };

        let host_id_pub = host_identity.public_bytes();
        let transcript = compute_auth_transcript(
            room_id,
            &hello.client_device_id,
            &hello.client_id_pub,
            &host_id_pub,
            &hello.e_c_pub,
            &hello.nonce_c,
            &e_h_pub,
            &nonce_h,
        );
        let mac_h = compute_hmac(&derived.master, &[&transcript]);
        let sig_msg = build_auth_challenge_sign_msg(
            room_id,
            &hello.client_id_pub,
            &host_id_pub,
            &hello.e_c_pub,
            &e_h_pub,
            &hello.nonce_c,
            &nonce_h,
        );
        let sig_h = host_identity.sign(&sig_msg);

        let challenge = AuthChallenge {
            e_h_pub,
            nonce_h,
            host_id_pub,
            mac_h,
            sig_h,
            use_aes256gcm: use_aes,
        };

        let state = Self {
            master: derived.master,
            transcript,
            session_keys: derived.session.clone(),
            client_device_id: hello.client_device_id.clone(),
        };
        Ok((state, challenge))
    }

    /// Verifies `AuthConfirm.mac_c` in constant time and yields the 4 directional `SessionKeys`.
    pub fn process_confirm(self, confirm: &AuthConfirm) -> Result<SessionKeys, AuthReject> {
        if verify_hmac(&self.master, &[&self.transcript, AUTH_CONFIRM_LABEL], &confirm.mac_c).is_err()
        {
            return Err(AuthReject {
                code: AuthRejectCode::InvalidMac,
                reason: "AuthConfirm MAC verification failed".into(),
            });
        }
        Ok(self.session_keys.clone())
    }
}
