use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use tokio::sync::watch;
use zeroize::Zeroizing;

use core_proto::{
    HostPlatform, IdentityKeypair, PairingBundle, RelayEndpointConfig, VPS_KEY_AUTO_PAIR_CODE,
};
use core_transport::{
    NoiseTcpDirectoryChannel, NoiseUdpDirectoryChannel, TransportConnector, WssTextChannel,
};

const NOISE_DIR_TCP_FALLBACK_TTL: Duration = Duration::from_secs(60);

fn dir_tcp_fallback_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn should_skip_dir_noise_tcp(key: &str) -> bool {
    let now = std::time::Instant::now();
    let mut map = dir_tcp_fallback_cache().lock().unwrap();
    match map.get(key).copied() {
        Some(until) if now < until => true,
        Some(_) => {
            map.remove(key);
            false
        }
        None => false,
    }
}

fn record_dir_noise_tcp_fallback(key: &str) {
    let now = std::time::Instant::now();
    let mut map = dir_tcp_fallback_cache().lock().unwrap();
    if map.len() >= 128 && !map.contains_key(key) {
        map.retain(|_, until| now < *until);
        if map.len() >= 128 {
            map.clear();
        }
    }
    map.insert(key.to_owned(), now + NOISE_DIR_TCP_FALLBACK_TTL);
}

fn clear_dir_noise_tcp_fallback(key: &str) {
    dir_tcp_fallback_cache().lock().unwrap().remove(key);
}

enum DirChannel {
    Wss(Box<WssTextChannel>),
    NoiseTcp(Box<NoiseTcpDirectoryChannel>),
    Noise(NoiseUdpDirectoryChannel),
}

impl DirChannel {
    async fn send_text(&mut self, text: impl Into<String>) -> Result<(), core_transport::TransportError> {
        match self {
            Self::Wss(ch) => ch.send_text(text).await,
            Self::NoiseTcp(ch) => ch.send_text(text).await,
            Self::Noise(ch) => ch.send_text(text).await,
        }
    }

    async fn recv_text(&mut self) -> Result<Option<String>, core_transport::TransportError> {
        match self {
            Self::Wss(ch) => ch.recv_text().await,
            Self::NoiseTcp(ch) => ch.recv_text().await,
            Self::Noise(ch) => ch.recv_text().await,
        }
    }

    async fn close(&mut self) {
        match self {
            Self::Wss(ch) => ch.close().await,
            Self::NoiseTcp(ch) => ch.close().await,
            Self::Noise(ch) => ch.close().await,
        }
    }
}

async fn open_dir_stream_with_first_req(
    endpoint: &RelayEndpointConfig,
    req_json: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<(DirChannel, Option<String>), ClientError> {
    if endpoint.is_noise_udp() {
        let key = endpoint.udp_addr().unwrap_or_default();
        if !key.is_empty() && !should_skip_dir_noise_tcp(&key) {
            let tcp_timeout = connect_timeout.min(Duration::from_secs(3));
            match NoiseTcpDirectoryChannel::connect_stream_0rtt(endpoint, req_json, tcp_timeout)
                .await
            {
                Ok((ch, reply)) => {
                    clear_dir_noise_tcp_fallback(&key);
                    return Ok((DirChannel::NoiseTcp(Box::new(ch)), Some(reply)));
                }
                Err(e @ core_transport::TransportError::RelayAuthRejected { .. })
                | Err(e @ core_transport::TransportError::InsecureNonLocalRejected(_)) => {
                    return Err(e.into());
                }
                Err(_) => {
                    let (ch, reply) = NoiseUdpDirectoryChannel::connect_stream_0rtt(
                        endpoint,
                        req_json,
                        connect_timeout,
                    )
                    .await?;
                    record_dir_noise_tcp_fallback(&key);
                    return Ok((DirChannel::Noise(ch), Some(reply)));
                }
            }
        }
        let (ch, reply) =
            NoiseUdpDirectoryChannel::connect_stream_0rtt(endpoint, req_json, connect_timeout)
                .await?;
        return Ok((DirChannel::Noise(ch), Some(reply)));
    }
    let mut ch = WssTextChannel::connect(endpoint, VPS_DIRECTORY_PATH, connect_timeout).await?;
    match tokio::time::timeout(io_timeout, ch.send_text(req_json.to_owned())).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            ch.close().await;
            return Err(err.into());
        }
        Err(_) => {
            ch.close().await;
            return Err(ClientError::HandshakeTimeout);
        }
    }
    let reply = tokio::time::timeout(io_timeout, ch.recv_text())
        .await
        .map_err(|_| ClientError::HandshakeTimeout)?;
    match reply {
        Ok(opt) => Ok((DirChannel::Wss(Box::new(ch)), opt)),
        Err(err) => {
            ch.close().await;
            Err(err.into())
        }
    }
}

async fn dir_request_once(
    endpoint: &RelayEndpointConfig,
    req_json: String,
    timeout: Duration,
) -> Result<String, ClientError> {
    if endpoint.is_noise_udp() {
        let key = endpoint.udp_addr().unwrap_or_default();
        if !key.is_empty() && !should_skip_dir_noise_tcp(&key) {
            let tcp_timeout = timeout.min(Duration::from_secs(3));
            match NoiseTcpDirectoryChannel::request_once_0rtt(endpoint, &req_json, tcp_timeout)
                .await
            {
                Ok(resp) => {
                    clear_dir_noise_tcp_fallback(&key);
                    return Ok(resp);
                }
                Err(e @ core_transport::TransportError::RelayAuthRejected { .. })
                | Err(e @ core_transport::TransportError::InsecureNonLocalRejected(_)) => {
                    return Err(e.into());
                }
                Err(_) => {
                    let resp =
                        NoiseUdpDirectoryChannel::request_once_0rtt(endpoint, &req_json, timeout)
                            .await?;
                    record_dir_noise_tcp_fallback(&key);
                    return Ok(resp);
                }
            }
        }
        return Ok(
            NoiseUdpDirectoryChannel::request_once_0rtt(endpoint, &req_json, timeout).await?,
        );
    }
    let mut ch = WssTextChannel::connect(endpoint, VPS_DIRECTORY_PATH, timeout).await?;
    let send_res = tokio::time::timeout(timeout, ch.send_text(req_json))
        .await
        .map_err(|_| ClientError::HandshakeTimeout)?;
    if let Err(err) = send_res {
        ch.close().await;
        return Err(err.into());
    }
    let raw = match tokio::time::timeout(timeout, ch.recv_text()).await {
        Ok(Ok(Some(txt))) => txt,
        Ok(Ok(None)) => {
            ch.close().await;
            return Err(ClientError::Transport(
                "directory closed without response".into(),
            ));
        }
        Ok(Err(err)) => {
            ch.close().await;
            return Err(err.into());
        }
        Err(_) => {
            ch.close().await;
            return Err(ClientError::HandshakeTimeout);
        }
    };
    ch.close().await;
    Ok(raw)
}

use crate::config::{ClientCredential, CredentialStore, SessionConfig};
use crate::error::ClientError;
use crate::pairing::pair_with_bundle;

/// WebSocket path exposed on the relay server's TLS WSS listener for host presence discovery.
pub const VPS_DIRECTORY_PATH: &str = "/v1/directory";
pub const LEGACY_PREVIEW_JPEG_BYTES: usize = 64 * 1024;
pub const MAX_PREVIEW_JPEG_BYTES: usize = 256 * 1024;
pub const MAX_PREVIEW_B64_LEN: usize = 360 * 1024;
const PREVIEW_NONCE_LEN: usize = 12;
const PREVIEW_TAG_LEN: usize = 16;
const PREVIEW_KEY_INFO: &[u8] = b"relay-desktop-host-preview-v1";

/// User-selected clarity tier for out-of-session home previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewQualityPreset {
    Standard,
    #[default]
    Hd,
    Ultra,
}

impl PreviewQualityPreset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Hd => "hd",
            Self::Ultra => "ultra",
        }
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" => Self::Standard,
            "ultra" => Self::Ultra,
            _ => Self::Hd,
        }
    }
}

/// Relay-negotiated preview directive pushed to the host announcer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewWatchDirective {
    pub active: bool,
    pub max_preview_bytes: usize,
    pub quality: PreviewQualityPreset,
}

impl Default for PreviewWatchDirective {
    fn default() -> Self {
        Self {
            active: false,
            max_preview_bytes: LEGACY_PREVIEW_JPEG_BYTES,
            quality: PreviewQualityPreset::Hd,
        }
    }
}

const DIRECTORY_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const DIRECTORY_IO_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECTORY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const DIRECTORY_RECONNECT_DELAY: Duration = Duration::from_secs(2);
const DIRECTORY_AUTH_RETRY_DELAY: Duration = Duration::from_secs(5);
const DIRECTORY_LEGACY_POLL_INTERVAL: Duration = Duration::from_secs(12);

/// Screen/display state reported by a host for out-of-session status cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostScreenState {
    #[default]
    Unknown,
    Active,
    Locked,
    ScreenOff,
    PrivacyBlackout,
}

impl HostScreenState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Active => "active",
            Self::Locked => "locked",
            Self::ScreenOff => "screen_off",
            Self::PrivacyBlackout => "privacy_blackout",
        }
    }

    pub fn from_wire_str(raw: &str) -> Self {
        match raw.trim() {
            "active" => Self::Active,
            "locked" => Self::Locked,
            "screen_off" => Self::ScreenOff,
            "privacy_blackout" => Self::PrivacyBlackout,
            _ => Self::Unknown,
        }
    }
}

/// Decrypted out-of-session host preview thumbnail delivered to directory watchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPreviewFrame {
    pub room_id: String,
    pub screen_state: HostScreenState,
    pub locked: bool,
    pub width: u16,
    pub height: u16,
    pub captured_at_ms: u64,
    pub jpeg_bytes: Vec<u8>,
}

/// Host-side plaintext preview thumbnail ready to be encrypted and uploaded over `/v1/directory`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPreviewUpload {
    pub screen_state: HostScreenState,
    pub locked: bool,
    pub width: u16,
    pub height: u16,
    pub captured_at_ms: u64,
    pub jpeg_bytes: Option<Vec<u8>>,
}

/// An online host announced to the personal VPS directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineHostEntry {
    pub room_id: String,
    pub host_name: String,
    pub host_id_pub: [u8; 32],
    pub host_id_pub_hex: String,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub in_session: bool,
    pub active_client_name: Option<String>,
    pub online_since_ms: u64,
    pub locked: bool,
    pub screen_state: HostScreenState,
    pub platform: HostPlatform,
}

/// Live presence snapshot published by a Windows or Android host to the VPS directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAnnounceStatus {
    pub room_id: String,
    pub host_name: String,
    pub host_id_pub: [u8; 32],
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub in_session: bool,
    pub active_client_name: Option<String>,
    pub locked: bool,
    pub screen_state: HostScreenState,
    pub platform: HostPlatform,
}

#[derive(Debug, Deserialize)]
struct WireOnlineHost {
    room_id: String,
    host_name: String,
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
    online_since_ms: u64,
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    screen_state: String,
    #[serde(default)]
    platform: String,
}

#[derive(Debug, Deserialize)]
struct WireHostPreview {
    room_id: String,
    host_id_pub_hex: String,
    #[serde(default)]
    screen_state: String,
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    width: u16,
    #[serde(default)]
    height: u16,
    #[serde(default)]
    captured_at_ms: u64,
    #[serde(default)]
    preview_b64: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListHostsResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    hosts: Vec<WireOnlineHost>,
}

#[derive(Debug, Deserialize)]
struct DirectoryServerMsg {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    preview_watch: Option<bool>,
    #[serde(default)]
    max_preview_bytes: Option<usize>,
    #[serde(default)]
    preview_quality: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WatcherServerMsg {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    hosts: Option<Vec<WireOnlineHost>>,
    #[serde(default)]
    preview: Option<WireHostPreview>,
}

fn derive_preview_key(relay_token: &str, host_id_pub: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(Some(host_id_pub), relay_token.as_bytes());
    let mut key = Zeroizing::new([0u8; 32]);
    hk.expand(PREVIEW_KEY_INFO, &mut *key)
        .expect("HKDF expand for 32-byte key");
    key
}

fn build_preview_aad(
    room_id: &str,
    width: u16,
    height: u16,
    screen_state: HostScreenState,
    locked: bool,
    captured_at_ms: u64,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(room_id.len() + 32);
    aad.extend_from_slice(b"preview-v1|");
    aad.extend_from_slice(room_id.as_bytes());
    aad.push(b'|');
    aad.extend_from_slice(&width.to_be_bytes());
    aad.extend_from_slice(&height.to_be_bytes());
    aad.extend_from_slice(screen_state.as_str().as_bytes());
    aad.push(if locked { 1 } else { 0 });
    aad.extend_from_slice(&captured_at_ms.to_be_bytes());
    aad
}

/// Encrypts a host preview JPEG thumbnail with `ChaCha20-Poly1305` under a key derived from
/// `relay_token` and `host_id_pub` so the relay VPS only ever forwards/caches opaque ciphertext.
pub fn encrypt_host_preview(
    relay_token: &str,
    host_id_pub: &[u8; 32],
    room_id: &str,
    upload: &HostPreviewUpload,
) -> Result<Option<String>, ClientError> {
    let Some(ref jpeg) = upload.jpeg_bytes else {
        return Ok(None);
    };
    if jpeg.is_empty() {
        return Ok(None);
    }
    if jpeg.len() > MAX_PREVIEW_JPEG_BYTES {
        return Err(ClientError::Transport(format!(
            "preview jpeg too large: {} bytes",
            jpeg.len()
        )));
    }
    let key = derive_preview_key(relay_token, host_id_pub);
    let cipher = ChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|e| ClientError::Transport(format!("preview cipher init failed: {e}")))?;
    let mut nonce_bytes = [0u8; PREVIEW_NONCE_LEN];
    OsRng.fill_bytes(&mut nonce_bytes);
    let aad = build_preview_aad(
        room_id,
        upload.width,
        upload.height,
        upload.screen_state,
        upload.locked,
        upload.captured_at_ms,
    );
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: jpeg.as_slice(),
                aad: aad.as_slice(),
            },
        )
        .map_err(|e| ClientError::Transport(format!("preview encrypt failed: {e}")))?;
    let mut wire = Vec::with_capacity(PREVIEW_NONCE_LEN + ciphertext.len());
    wire.extend_from_slice(&nonce_bytes);
    wire.extend_from_slice(&ciphertext);
    let b64 = BASE64_STANDARD.encode(&wire);
    if b64.len() > MAX_PREVIEW_B64_LEN {
        return Err(ClientError::Transport(format!(
            "encoded preview exceeds limit: {}",
            b64.len()
        )));
    }
    Ok(Some(b64))
}

/// Decrypts and authenticates an encrypted host preview JPEG received from `/v1/directory`.
#[allow(clippy::too_many_arguments)]
pub fn decrypt_host_preview(
    relay_token: &str,
    host_id_pub: &[u8; 32],
    room_id: &str,
    screen_state: HostScreenState,
    locked: bool,
    width: u16,
    height: u16,
    captured_at_ms: u64,
    preview_b64: &str,
) -> Result<Vec<u8>, ClientError> {
    if preview_b64.len() > MAX_PREVIEW_B64_LEN {
        return Err(ClientError::Transport(
            "preview base64 payload exceeds limit".into(),
        ));
    }
    let raw = BASE64_STANDARD
        .decode(preview_b64.as_bytes())
        .map_err(|e| ClientError::Transport(format!("invalid preview base64: {e}")))?;
    if raw.len() < PREVIEW_NONCE_LEN + PREVIEW_TAG_LEN {
        return Err(ClientError::Transport("preview ciphertext truncated".into()));
    }
    let (nonce_bytes, ct) = raw.split_at(PREVIEW_NONCE_LEN);
    let key = derive_preview_key(relay_token, host_id_pub);
    let cipher = ChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|e| ClientError::Transport(format!("preview cipher init failed: {e}")))?;
    let aad = build_preview_aad(room_id, width, height, screen_state, locked, captured_at_ms);
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(nonce_bytes),
            Payload {
                msg: ct,
                aad: aad.as_slice(),
            },
        )
        .map_err(|_| ClientError::Transport("preview authentication failed".into()))?;
    if plaintext.len() > MAX_PREVIEW_JPEG_BYTES {
        return Err(ClientError::Transport(
            "decrypted preview jpeg exceeds limit".into(),
        ));
    }
    Ok(plaintext)
}

/// GeoIP access-guard enforcement mode configured on a relay server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeoPolicyMode {
    #[default]
    Auto,
    BlockCn,
    BlockNonCn,
    AllowAll,
}

impl GeoPolicyMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::BlockCn => "block_cn",
            Self::BlockNonCn => "block_non_cn",
            Self::AllowAll => "allow_all",
        }
    }
}

/// Detected deployment region of the relay server's `public_host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsRegion {
    Cn,
    Overseas,
    Local,
}

/// Live GeoIP access-guard status returned by `/v1/directory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayGeoPolicyStatus {
    pub configured: GeoPolicyMode,
    pub effective: GeoPolicyMode,
    pub vps_region: VpsRegion,
    pub blocked_count: u64,
    pub cn_v4_ranges: u64,
    pub cn_v6_ranges: u64,
}

#[derive(Debug, Deserialize)]
struct GeoPolicyWireResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    configured: Option<GeoPolicyMode>,
    #[serde(default)]
    effective: Option<GeoPolicyMode>,
    #[serde(default)]
    vps_region: Option<VpsRegion>,
    #[serde(default)]
    blocked_count: u64,
    #[serde(default)]
    cn_v4_ranges: u64,
    #[serde(default)]
    cn_v6_ranges: u64,
}

async fn send_geo_policy_directory_cmd(
    endpoint: &RelayEndpointConfig,
    req_json: String,
    timeout: Duration,
) -> Result<RelayGeoPolicyStatus, ClientError> {
    let raw = dir_request_once(endpoint, req_json, timeout).await?;

    let resp: GeoPolicyWireResponse = serde_json::from_str(&raw)
        .map_err(|e| ClientError::Transport(format!("invalid geo policy response: {e}")))?;
    if !resp.ok {
        let msg = resp
            .error
            .unwrap_or_else(|| "directory geo policy request rejected".into());
        if msg.contains("relay_token") {
            return Err(ClientError::RelayAuthRejected(msg));
        }
        return Err(ClientError::Transport(msg));
    }

    Ok(RelayGeoPolicyStatus {
        configured: resp
            .configured
            .ok_or_else(|| ClientError::Transport("missing configured field in geo policy".into()))?,
        effective: resp
            .effective
            .ok_or_else(|| ClientError::Transport("missing effective field in geo policy".into()))?,
        vps_region: resp
            .vps_region
            .ok_or_else(|| ClientError::Transport("missing vps_region field in geo policy".into()))?,
        blocked_count: resp.blocked_count,
        cn_v4_ranges: resp.cn_v4_ranges,
        cn_v6_ranges: resp.cn_v6_ranges,
    })
}

/// Queries the VPS `/v1/directory` endpoint for the active GeoIP access-guard policy & stats.
pub async fn fetch_relay_geo_policy(
    endpoint: &RelayEndpointConfig,
    timeout: Duration,
) -> Result<RelayGeoPolicyStatus, ClientError> {
    let req = json!({
        "relay_token": endpoint.relay_token,
        "action": "get_geo_policy",
    })
    .to_string();
    send_geo_policy_directory_cmd(endpoint, req, timeout).await
}

/// Updates the live VPS GeoIP access-guard policy over `/v1/directory` and returns the
/// resulting persisted policy status.
pub async fn set_relay_geo_policy(
    endpoint: &RelayEndpointConfig,
    mode: GeoPolicyMode,
    timeout: Duration,
) -> Result<RelayGeoPolicyStatus, ClientError> {
    let req = json!({
        "relay_token": endpoint.relay_token,
        "action": "set_geo_policy",
        "policy": mode.as_str(),
    })
    .to_string();
    send_geo_policy_directory_cmd(endpoint, req, timeout).await
}

/// Queries the personal VPS `/v1/directory` for all currently online hosts
/// sharing the same `relay_token`.
pub async fn discover_online_hosts(
    endpoint: &RelayEndpointConfig,
    timeout: Duration,
) -> Result<Vec<OnlineHostEntry>, ClientError> {
    let req = json!({
        "relay_token": endpoint.relay_token,
        "action": "list_hosts",
    })
    .to_string();
    let raw = dir_request_once(endpoint, req, timeout).await?;

    let resp: ListHostsResponse = serde_json::from_str(&raw)
        .map_err(|e| ClientError::Transport(format!("invalid directory response: {e}")))?;
    if !resp.ok {
        let msg = resp.error.unwrap_or_else(|| "directory request rejected".into());
        if msg.contains("relay_token") {
            return Err(ClientError::RelayAuthRejected(msg));
        }
        return Err(ClientError::Transport(msg));
    }
    Ok(parse_wire_hosts(resp.hosts))
}

fn parse_wire_hosts(raw_hosts: Vec<WireOnlineHost>) -> Vec<OnlineHostEntry> {
    let mut out = Vec::with_capacity(raw_hosts.len());
    for h in raw_hosts {
        let Ok(bytes) = hex::decode(&h.host_id_pub_hex) else {
            continue;
        };
        let Ok(host_id_pub) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            continue;
        };
        out.push(OnlineHostEntry {
            room_id: h.room_id,
            host_name: h.host_name,
            host_id_pub,
            host_id_pub_hex: h.host_id_pub_hex,
            width: h.width,
            height: h.height,
            fps: h.fps,
            in_session: h.in_session,
            active_client_name: h.active_client_name,
            online_since_ms: h.online_since_ms,
            locked: h.locked,
            screen_state: HostScreenState::from_wire_str(&h.screen_state),
            platform: HostPlatform::from_wire_str(&h.platform),
        });
    }
    out
}

fn build_announce_json(relay_token: &str, st: &HostAnnounceStatus) -> String {
    json!({
        "relay_token": relay_token,
        "action": "announce_host",
        "room_id": st.room_id,
        "host_name": st.host_name,
        "host_id_pub_hex": hex::encode(st.host_id_pub),
        "width": st.width,
        "height": st.height,
        "fps": st.fps,
        "in_session": st.in_session,
        "active_client_name": st.active_client_name,
        "locked": st.locked,
        "screen_state": st.screen_state.as_str(),
        "platform": st.platform.as_str(),
    })
    .to_string()
}

fn set_preview_watch(tx: Option<&watch::Sender<bool>>, active: bool) {
    if let Some(sender) = tx {
        sender.send_if_modified(|v| {
            if *v != active {
                *v = active;
                true
            } else {
                false
            }
        });
    }
}

fn set_preview_directive(
    tx: Option<&watch::Sender<PreviewWatchDirective>>,
    next: PreviewWatchDirective,
) {
    if let Some(sender) = tx {
        sender.send_if_modified(|cur| {
            if *cur != next {
                *cur = next;
                true
            } else {
                false
            }
        });
    }
}

fn apply_server_directive(
    current: &mut PreviewWatchDirective,
    active_opt: Option<bool>,
    max_bytes_opt: Option<usize>,
    quality_opt: Option<&str>,
) -> PreviewWatchDirective {
    if let Some(active) = active_opt {
        current.active = active;
    }
    if let Some(max_bytes) = max_bytes_opt {
        current.max_preview_bytes = max_bytes.clamp(LEGACY_PREVIEW_JPEG_BYTES, MAX_PREVIEW_JPEG_BYTES);
    }
    if let Some(q) = quality_opt {
        current.quality = PreviewQualityPreset::from_wire_str(q);
    }
    *current
}

/// Long-running Host task that announces this machine to the personal VPS `/v1/directory`,
/// streams live status changes (display size, active client), enforces bounded send/ack
/// liveness timeouts (reconnecting before relay's 70s eviction), and auto-reconnects on drops.
pub async fn run_host_directory_announcer(
    endpoint: RelayEndpointConfig,
    status_rx: watch::Receiver<HostAnnounceStatus>,
    shutdown_rx: watch::Receiver<bool>,
) {
    run_host_directory_announcer_impl(
        endpoint,
        status_rx,
        None,
        None,
        None,
        shutdown_rx,
        DIRECTORY_CONNECT_TIMEOUT,
        DIRECTORY_IO_TIMEOUT,
        DIRECTORY_KEEPALIVE_INTERVAL,
        DIRECTORY_RECONNECT_DELAY,
    )
    .await;
}

/// Host directory announcer with watcher-driven encrypted preview thumbnail uploads.
pub async fn run_host_directory_announcer_with_preview(
    endpoint: RelayEndpointConfig,
    status_rx: watch::Receiver<HostAnnounceStatus>,
    preview_watch_tx: watch::Sender<bool>,
    preview_rx: watch::Receiver<Option<HostPreviewUpload>>,
    shutdown_rx: watch::Receiver<bool>,
) {
    run_host_directory_announcer_impl(
        endpoint,
        status_rx,
        Some(preview_watch_tx),
        None,
        Some(preview_rx),
        shutdown_rx,
        DIRECTORY_CONNECT_TIMEOUT,
        DIRECTORY_IO_TIMEOUT,
        DIRECTORY_KEEPALIVE_INTERVAL,
        DIRECTORY_RECONNECT_DELAY,
    )
    .await;
}

/// Host directory announcer publishing full relay-negotiated preview directives
/// (`active`, `max_preview_bytes`, `preview_quality`). Falls back cleanly to `64 KiB` against
/// legacy relay servers that omit `max_preview_bytes`.
pub async fn run_host_directory_announcer_with_directive(
    endpoint: RelayEndpointConfig,
    status_rx: watch::Receiver<HostAnnounceStatus>,
    preview_directive_tx: watch::Sender<PreviewWatchDirective>,
    preview_rx: watch::Receiver<Option<HostPreviewUpload>>,
    shutdown_rx: watch::Receiver<bool>,
) {
    run_host_directory_announcer_impl(
        endpoint,
        status_rx,
        None,
        Some(preview_directive_tx),
        Some(preview_rx),
        shutdown_rx,
        DIRECTORY_CONNECT_TIMEOUT,
        DIRECTORY_IO_TIMEOUT,
        DIRECTORY_KEEPALIVE_INTERVAL,
        DIRECTORY_RECONNECT_DELAY,
    )
    .await;
}

/// Configurable variant of [`run_host_directory_announcer`] allowing deterministic liveness tests.
pub async fn run_host_directory_announcer_with_timeouts(
    endpoint: RelayEndpointConfig,
    status_rx: watch::Receiver<HostAnnounceStatus>,
    shutdown_rx: watch::Receiver<bool>,
    connect_timeout: Duration,
    io_timeout: Duration,
    keepalive_interval: Duration,
    reconnect_delay: Duration,
) {
    run_host_directory_announcer_impl(
        endpoint,
        status_rx,
        None,
        None,
        None,
        shutdown_rx,
        connect_timeout,
        io_timeout,
        keepalive_interval,
        reconnect_delay,
    )
    .await;
}

fn jittered_dir_backoff(base: Duration, attempt: u32) -> Duration {
    let cap = if base < Duration::from_millis(500) {
        base.saturating_mul(8)
    } else {
        Duration::from_secs(30)
    };
    let shift = attempt.min(10);
    let exp = base.saturating_mul(1u32 << shift).min(cap);
    let max_jitter = (exp.as_millis() as u64 / 4).max(1);
    let jitter_ms = rand::random::<u64>() % max_jitter;
    exp.saturating_add(Duration::from_millis(jitter_ms)).min(cap)
}

#[allow(clippy::too_many_arguments)]
async fn run_host_directory_announcer_impl(
    endpoint: RelayEndpointConfig,
    mut status_rx: watch::Receiver<HostAnnounceStatus>,
    preview_watch_tx: Option<watch::Sender<bool>>,
    preview_directive_tx: Option<watch::Sender<PreviewWatchDirective>>,
    mut preview_rx: Option<watch::Receiver<Option<HostPreviewUpload>>>,
    mut shutdown_rx: watch::Receiver<bool>,
    connect_timeout: Duration,
    io_timeout: Duration,
    keepalive_interval: Duration,
    reconnect_delay: Duration,
) {
    let mut retry_attempt: u32 = 0;
    loop {
        let mut current_directive = PreviewWatchDirective::default();
        set_preview_watch(preview_watch_tx.as_ref(), false);
        set_preview_directive(preview_directive_tx.as_ref(), current_directive);
        if *shutdown_rx.borrow() {
            return;
        }

        let (init_room_id, init_host_pub, init_payload) = {
            let st = status_rx.borrow_and_update();
            (
                st.room_id.clone(),
                st.host_id_pub,
                build_announce_json(&endpoint.relay_token, &st),
            )
        };
        let open_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            r = open_dir_stream_with_first_req(&endpoint, &init_payload, connect_timeout, io_timeout) => r,
        };

        let (mut ch, first_opt) = match open_res {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!(error = %err, "vps directory connect failed; retrying");
                let delay = jittered_dir_backoff(reconnect_delay, retry_attempt);
                retry_attempt = retry_attempt.saturating_add(1);
                if sleep_or_shutdown(delay, &mut shutdown_rx).await {
                    return;
                }
                continue;
            }
        };

        let ack_raw: Result<Result<Option<String>, core_transport::TransportError>, ()> =
            Ok(Ok(first_opt));
        match ack_raw {
            Ok(Ok(Some(txt))) => {
                if let Ok(msg) = serde_json::from_str::<DirectoryServerMsg>(&txt) {
                    if msg.ok == Some(false) {
                        let msg_err = msg.error.unwrap_or_default();
                        tracing::warn!(error = %msg_err, "vps directory announce rejected");
                        ch.close().await;
                        let delay = if msg_err.contains("relay_token") {
                            DIRECTORY_AUTH_RETRY_DELAY
                                .min(reconnect_delay.max(Duration::from_millis(100)) * 3)
                        } else {
                            jittered_dir_backoff(reconnect_delay, retry_attempt)
                        };
                        retry_attempt = retry_attempt.saturating_add(1);
                        if sleep_or_shutdown(delay, &mut shutdown_rx).await {
                            return;
                        }
                        continue;
                    }
                    retry_attempt = 0;
                    let next_dir = apply_server_directive(
                        &mut current_directive,
                        msg.preview_watch,
                        msg.max_preview_bytes,
                        msg.preview_quality.as_deref(),
                    );
                    set_preview_watch(preview_watch_tx.as_ref(), next_dir.active);
                    set_preview_directive(preview_directive_tx.as_ref(), next_dir);
                } else {
                    retry_attempt = 0;
                }
            }
            _ => {
                ch.close().await;
                let delay = jittered_dir_backoff(reconnect_delay, retry_attempt);
                retry_attempt = retry_attempt.saturating_add(1);
                if sleep_or_shutdown(delay, &mut shutdown_rx).await {
                    return;
                }
                continue;
            }
        }

        tracing::info!("announced host online to personal VPS directory");
        let mut keepalive = tokio::time::interval(keepalive_interval);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await; // consume immediate tick
        let mut awaiting_ack_deadline: Option<tokio::time::Instant> = None;

        loop {
            let ack_sleep = async {
                match awaiting_ack_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let preview_changed = async {
                match preview_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        set_preview_watch(preview_watch_tx.as_ref(), false);
                        set_preview_directive(
                            preview_directive_tx.as_ref(),
                            PreviewWatchDirective::default(),
                        );
                        ch.close().await;
                        return;
                    }
                }
                _ = ack_sleep => {
                    tracing::warn!("vps directory keepalive ack timed out; reconnecting");
                    break;
                }
                changed = status_rx.changed() => {
                    if changed.is_err() {
                        set_preview_watch(preview_watch_tx.as_ref(), false);
                        set_preview_directive(
                            preview_directive_tx.as_ref(),
                            PreviewWatchDirective::default(),
                        );
                        ch.close().await;
                        return;
                    }
                    let payload = {
                        let st = status_rx.borrow_and_update();
                        build_announce_json(&endpoint.relay_token, &st)
                    };
                    if !matches!(
                        tokio::time::timeout(io_timeout, ch.send_text(payload)).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                    awaiting_ack_deadline.get_or_insert_with(|| tokio::time::Instant::now() + io_timeout);
                }
                p_chg = preview_changed => {
                    match p_chg {
                        Ok(()) => {
                            let maybe_upload = preview_rx
                                .as_mut()
                                .and_then(|rx| rx.borrow_and_update().clone());
                            let watch_on = preview_watch_tx
                                .as_ref()
                                .is_some_and(|tx| *tx.borrow())
                                || preview_directive_tx
                                    .as_ref()
                                    .is_some_and(|tx| tx.borrow().active);
                            if watch_on {
                                if let Some(upload) = maybe_upload {
                                    match encrypt_host_preview(
                                        &endpoint.relay_token,
                                        &init_host_pub,
                                        &init_room_id,
                                        &upload,
                                    ) {
                                        Ok(preview_b64) => {
                                            let payload = json!({
                                                "relay_token": endpoint.relay_token,
                                                "action": "preview_frame",
                                                "room_id": init_room_id,
                                                "screen_state": upload.screen_state.as_str(),
                                                "locked": upload.locked,
                                                "width": upload.width,
                                                "height": upload.height,
                                                "captured_at_ms": upload.captured_at_ms,
                                                "preview_b64": preview_b64,
                                            })
                                            .to_string();
                                            if !matches!(
                                                tokio::time::timeout(io_timeout, ch.send_text(payload)).await,
                                                Ok(Ok(()))
                                            ) {
                                                break;
                                            }
                                            awaiting_ack_deadline.get_or_insert_with(|| tokio::time::Instant::now() + io_timeout);
                                        }
                                        Err(err) => {
                                            tracing::debug!(error = %err, "skipped preview upload");
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            // Sender dropped: disable branch so `biased` select! cannot spin at 100% CPU.
                            preview_rx = None;
                        }
                    }
                }
                _ = keepalive.tick() => {
                    let payload = {
                        let st = status_rx.borrow();
                        build_announce_json(&endpoint.relay_token, &st)
                    };
                    if !matches!(
                        tokio::time::timeout(io_timeout, ch.send_text(payload)).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                    awaiting_ack_deadline.get_or_insert_with(|| tokio::time::Instant::now() + io_timeout);
                }
                incoming = ch.recv_text() => {
                    match incoming {
                        Ok(Some(txt)) => {
                            if let Ok(msg) = serde_json::from_str::<DirectoryServerMsg>(&txt) {
                                if msg.event.as_deref() == Some("preview_watch") {
                                    let next_dir = apply_server_directive(
                                        &mut current_directive,
                                        msg.active,
                                        msg.max_preview_bytes,
                                        msg.preview_quality.as_deref(),
                                    );
                                    set_preview_watch(preview_watch_tx.as_ref(), next_dir.active);
                                    set_preview_directive(preview_directive_tx.as_ref(), next_dir);
                                }
                                if let Some(ok) = msg.ok {
                                    awaiting_ack_deadline = None;
                                    if !ok {
                                        tracing::warn!(error = ?msg.error, "vps directory update rejected; reconnecting");
                                        break;
                                    }
                                }
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }

        set_preview_watch(preview_watch_tx.as_ref(), false);
        set_preview_directive(
            preview_directive_tx.as_ref(),
            PreviewWatchDirective::default(),
        );
        ch.close().await;
        let delay = jittered_dir_backoff(reconnect_delay, retry_attempt);
        retry_attempt = retry_attempt.saturating_add(1);
        if sleep_or_shutdown(delay, &mut shutdown_rx).await {
            return;
        }
    }
}

/// Long-running client watcher subscribing to `/v1/directory` (`watch_directory`) for real-time
/// host online/lock/screen state and encrypted desktop preview thumbnails.
///
/// Automatically falls back to periodic `list_hosts` polling against older relay servers that
/// respond with `unknown action`.
pub async fn run_directory_watcher<FHosts, FPreview>(
    endpoint: RelayEndpointConfig,
    shutdown_rx: watch::Receiver<bool>,
    on_hosts: FHosts,
    on_preview: FPreview,
) where
    FHosts: FnMut(Vec<OnlineHostEntry>) + Send + 'static,
    FPreview: FnMut(HostPreviewFrame) + Send + 'static,
{
    let (_tx, rx) = watch::channel(PreviewQualityPreset::Hd);
    run_directory_watcher_with_quality(endpoint, rx, shutdown_rx, on_hosts, on_preview).await;
}

/// Variant of [`run_directory_watcher`] that sends the client's desired `preview_quality` tier
/// on subscribe and dynamically pushes `set_preview_quality` updates without reconnecting.
pub async fn run_directory_watcher_with_quality<FHosts, FPreview>(
    endpoint: RelayEndpointConfig,
    mut quality_rx: watch::Receiver<PreviewQualityPreset>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut on_hosts: FHosts,
    mut on_preview: FPreview,
) where
    FHosts: FnMut(Vec<OnlineHostEntry>) + Send + 'static,
    FPreview: FnMut(HostPreviewFrame) + Send + 'static,
{
    let mut backoff = Duration::from_secs(1);
    let mut quality_closed = false;
    loop {
        if *shutdown_rx.borrow() {
            return;
        }

        let initial_quality = *quality_rx.borrow_and_update();
        let sub_req = json!({
            "relay_token": endpoint.relay_token,
            "action": "watch_directory",
            "preview_quality": initial_quality.as_str(),
        })
        .to_string();
        let open_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            r = open_dir_stream_with_first_req(&endpoint, &sub_req, DIRECTORY_CONNECT_TIMEOUT, DIRECTORY_IO_TIMEOUT) => r,
        };

        let (mut ch, first_opt) = match open_res {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!(error = %err, "directory watcher connect failed; retrying");
                if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(8));
                continue;
            }
        };

        let first: Result<Result<Option<String>, core_transport::TransportError>, ()> =
            Ok(Ok(first_opt));
        match first {
            Ok(Ok(Some(txt))) => match serde_json::from_str::<WatcherServerMsg>(&txt) {
                Ok(msg) if msg.ok == Some(false) => {
                    let err_msg = msg.error.unwrap_or_default();
                    ch.close().await;
                    if err_msg.contains("unknown action") {
                        tracing::info!("relay server lacks watch_directory; falling back to list_hosts polling");
                        const LEGACY_REPROBE_POLLS: usize = 5;
                        for _ in 0..LEGACY_REPROBE_POLLS {
                            let poll_res = tokio::select! {
                                biased;
                                res = shutdown_rx.changed() => {
                                    if res.is_err() || *shutdown_rx.borrow() {
                                        return;
                                    }
                                    continue;
                                }
                                r = discover_online_hosts(&endpoint, DIRECTORY_IO_TIMEOUT) => r,
                            };
                            if let Ok(hosts) = poll_res {
                                on_hosts(hosts);
                            }
                            if sleep_or_shutdown(DIRECTORY_LEGACY_POLL_INTERVAL, &mut shutdown_rx)
                                .await
                            {
                                return;
                            }
                        }
                        continue;
                    }
                    let delay = if err_msg.contains("relay_token") {
                        DIRECTORY_AUTH_RETRY_DELAY
                    } else {
                        backoff
                    };
                    if sleep_or_shutdown(delay, &mut shutdown_rx).await {
                        return;
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(8));
                    continue;
                }
                Ok(msg) if msg.event.as_deref() == Some("hosts") => {
                    backoff = Duration::from_secs(1);
                    if let Some(raw_hosts) = msg.hosts {
                        on_hosts(parse_wire_hosts(raw_hosts));
                    }
                }
                _ => {
                    ch.close().await;
                    if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                        return;
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(8));
                    continue;
                }
            },
            _ => {
                ch.close().await;
                if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(8));
                continue;
            }
        }

        let mut keepalive = tokio::time::interval(DIRECTORY_KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await;
        let mut awaiting_ack_deadline: Option<tokio::time::Instant> = None;

        loop {
            let ack_sleep = async {
                match awaiting_ack_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        ch.close().await;
                        return;
                    }
                }
                _ = ack_sleep => {
                    tracing::debug!("directory watcher keepalive pong timed out; reconnecting");
                    break;
                }
                q_chg = quality_rx.changed(), if !quality_closed => {
                    if q_chg.is_ok() {
                        let q = *quality_rx.borrow_and_update();
                        let req = json!({
                            "relay_token": endpoint.relay_token,
                            "action": "set_preview_quality",
                            "preview_quality": q.as_str(),
                        })
                        .to_string();
                        if !matches!(
                            tokio::time::timeout(DIRECTORY_IO_TIMEOUT, ch.send_text(req)).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                        awaiting_ack_deadline.get_or_insert_with(|| tokio::time::Instant::now() + DIRECTORY_IO_TIMEOUT);
                    } else {
                        // Sender dropped: disable branch so `biased` select! cannot spin at 100% CPU.
                        quality_closed = true;
                    }
                }
                _ = keepalive.tick() => {
                    let ping = json!({
                        "relay_token": endpoint.relay_token,
                        "action": "ping",
                    })
                    .to_string();
                    if !matches!(
                        tokio::time::timeout(DIRECTORY_IO_TIMEOUT, ch.send_text(ping)).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                    awaiting_ack_deadline.get_or_insert_with(|| tokio::time::Instant::now() + DIRECTORY_IO_TIMEOUT);
                }
                incoming = ch.recv_text() => {
                    match incoming {
                        Ok(Some(txt)) => {
                            if let Ok(msg) = serde_json::from_str::<WatcherServerMsg>(&txt) {
                                if msg.ok.is_some() || msg.event.as_deref() == Some("pong") {
                                    awaiting_ack_deadline = None;
                                    if msg.ok == Some(false) {
                                        let err_msg = msg.error.unwrap_or_default();
                                        if err_msg.contains("relay_token") {
                                            tracing::warn!(error = %err_msg, "directory watcher rejected token; reconnecting");
                                            break;
                                        }
                                        tracing::debug!(error = %err_msg, "directory watcher command rejected (legacy relay?); continuing");
                                    }
                                }
                                match msg.event.as_deref() {
                                    Some("hosts") => {
                                        if let Some(raw_hosts) = msg.hosts {
                                            on_hosts(parse_wire_hosts(raw_hosts));
                                        }
                                    }
                                    Some("preview") => {
                                        if let Some(prev) = msg.preview {
                                            if let Some(frame) = decode_wire_preview(&endpoint.relay_token, prev) {
                                                on_preview(frame);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }

        ch.close().await;
        if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
            return;
        }
        backoff = (backoff * 2).min(Duration::from_secs(8));
    }
}

fn decode_wire_preview(relay_token: &str, prev: WireHostPreview) -> Option<HostPreviewFrame> {
    let pub_bytes = hex::decode(&prev.host_id_pub_hex).ok()?;
    let host_id_pub = <[u8; 32]>::try_from(pub_bytes.as_slice()).ok()?;
    let screen_state = HostScreenState::from_wire_str(&prev.screen_state);
    let jpeg_bytes = match prev.preview_b64.as_deref().filter(|s| !s.is_empty()) {
        Some(b64) => match decrypt_host_preview(
            relay_token,
            &host_id_pub,
            &prev.room_id,
            screen_state,
            prev.locked,
            prev.width,
            prev.height,
            prev.captured_at_ms,
            b64,
        ) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(room_id = %prev.room_id, error = %err, "dropped invalid preview frame");
                return None;
            }
        },
        None => Vec::new(),
    };
    Some(HostPreviewFrame {
        room_id: prev.room_id,
        screen_state,
        locked: prev.locked,
        width: prev.width,
        height: prev.height,
        captured_at_ms: prev.captured_at_ms,
        jpeg_bytes,
    })
}

async fn sleep_or_shutdown(delay: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow(),
        _ = tokio::time::sleep(delay) => false,
    }
}

/// Performs first-time E2EE enrollment with an online host discovered through the shared
/// personal VPS key (no expiring 5-minute pairing code required; blocked devices remain rejected).
#[allow(clippy::too_many_arguments)]
pub async fn enroll_with_vps_key(
    endpoint: &RelayEndpointConfig,
    room_id: &str,
    host_id_pub: [u8; 32],
    identity: &IdentityKeypair,
    device_name: &str,
    connector: Arc<dyn TransportConnector>,
    store: &dyn CredentialStore,
    config: &SessionConfig,
) -> Result<ClientCredential, ClientError> {
    let bundle = PairingBundle {
        room_id: room_id.to_owned(),
        pairing_code: VPS_KEY_AUTO_PAIR_CODE.to_owned(),
        host_id_pub,
        relay_config: endpoint.clone(),
    };
    pair_with_bundle(&bundle, identity, device_name, connector, store, config).await
}

#[cfg(test)]
mod preview_negotiation_tests {
    use super::*;

    #[test]
    fn preview_roundtrip_accepts_200kib_and_directive_defaults_to_legacy_64k() {
        let host_pub = [0x42u8; 32];
        let payload = vec![0xABu8; 200 * 1024];
        let upload = HostPreviewUpload {
            screen_state: HostScreenState::Active,
            locked: false,
            width: 960,
            height: 600,
            captured_at_ms: 1_700_000_000_000,
            jpeg_bytes: Some(payload.clone()),
        };
        let b64 = encrypt_host_preview("tok-256k", &host_pub, "room-a", &upload)
            .expect("encrypt 200k")
            .expect("some b64");
        let dec = decrypt_host_preview(
            "tok-256k",
            &host_pub,
            "room-a",
            HostScreenState::Active,
            false,
            960,
            600,
            1_700_000_000_000,
            &b64,
        )
        .expect("decrypt 200k");
        assert_eq!(dec, payload);

        let mut dir = PreviewWatchDirective::default();
        assert_eq!(dir.max_preview_bytes, LEGACY_PREVIEW_JPEG_BYTES);
        assert_eq!(dir.quality, PreviewQualityPreset::Hd);
        // Legacy relay omits max_preview_bytes & preview_quality -> stays 64 KiB
        let legacy = apply_server_directive(&mut dir, Some(true), None, None);
        assert!(legacy.active);
        assert_eq!(legacy.max_preview_bytes, LEGACY_PREVIEW_JPEG_BYTES);
        // Upgraded relay advertises 256 KiB and ultra tier
        let upgraded = apply_server_directive(&mut dir, Some(true), Some(262_144), Some("ultra"));
        assert_eq!(upgraded.max_preview_bytes, MAX_PREVIEW_JPEG_BYTES);
        assert_eq!(upgraded.quality, PreviewQualityPreset::Ultra);
    }
}
