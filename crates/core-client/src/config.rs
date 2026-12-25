use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::Duration;

use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use core_proto::{
    ClientCapabilities, FecMode, IdentityKeypair, RelayEndpointConfig, TrustStore, VideoCodec,
};
use core_transport::traits::{DEFAULT_P2P_PROBE_TIMEOUT_MS, DEFAULT_P2P_RTT_THRESHOLD_MS};
use core_transport::{normalize_and_validate_ws_url, TransportMode};

use crate::error::ClientError;
use crate::heartbeat::{DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_HEARTBEAT_TIMEOUT};
use crate::reconnect::ReconnectConfig;

/// Persistent client-side pairing credential for a single host `room_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCredential {
    pub room_id: String,
    pub host_id_pub: [u8; 32],
    pub trust_secret: [u8; 32],
    pub relay_config: RelayEndpointConfig,
    pub paired_at_sec: u64,
}

impl Zeroize for ClientCredential {
    fn zeroize(&mut self) {
        self.trust_secret.zeroize();
        self.relay_config.relay_token.zeroize();
    }
}

impl ZeroizeOnDrop for ClientCredential {}

impl Drop for ClientCredential {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct PersistedCredentialState {
    identity_secret: Option<[u8; 32]>,
    credentials: Vec<ClientCredential>,
}

/// Legacy v1.0.0 `RelayEndpointConfig` wire/disk layout (5 fields, before `noise_pub` was added).
#[derive(Serialize, Deserialize)]
struct LegacyRelayEndpointConfigV1 {
    wss_url: String,
    quic_addr: Option<String>,
    relay_token: String,
    tls_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
}

impl From<LegacyRelayEndpointConfigV1> for RelayEndpointConfig {
    fn from(old: LegacyRelayEndpointConfigV1) -> Self {
        Self {
            wss_url: old.wss_url,
            quic_addr: old.quic_addr,
            relay_token: old.relay_token,
            tls_sha256: old.tls_sha256,
            allow_insecure_local: old.allow_insecure_local,
            noise_pub: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LegacyClientCredentialV1 {
    room_id: String,
    host_id_pub: [u8; 32],
    trust_secret: [u8; 32],
    relay_config: LegacyRelayEndpointConfigV1,
    paired_at_sec: u64,
}

impl Zeroize for LegacyClientCredentialV1 {
    fn zeroize(&mut self) {
        self.trust_secret.zeroize();
        self.relay_config.relay_token.zeroize();
    }
}

impl ZeroizeOnDrop for LegacyClientCredentialV1 {}

impl Drop for LegacyClientCredentialV1 {
    fn drop(&mut self) {
        self.zeroize();
    }
}

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct LegacyPersistedCredentialStateV1 {
    identity_secret: Option<[u8; 32]>,
    credentials: Vec<LegacyClientCredentialV1>,
}

impl From<LegacyPersistedCredentialStateV1> for PersistedCredentialState {
    fn from(mut old: LegacyPersistedCredentialStateV1) -> Self {
        let identity_secret = old.identity_secret.take();
        let credentials = std::mem::take(&mut old.credentials)
            .into_iter()
            .map(|mut c| ClientCredential {
                room_id: std::mem::take(&mut c.room_id),
                host_id_pub: c.host_id_pub,
                trust_secret: c.trust_secret,
                relay_config: RelayEndpointConfig {
                    wss_url: std::mem::take(&mut c.relay_config.wss_url),
                    quic_addr: c.relay_config.quic_addr.take(),
                    relay_token: std::mem::take(&mut c.relay_config.relay_token),
                    tls_sha256: c.relay_config.tls_sha256,
                    allow_insecure_local: c.relay_config.allow_insecure_local,
                    noise_pub: None,
                },
                paired_at_sec: c.paired_at_sec,
            })
            .collect();
        Self {
            identity_secret,
            credentials,
        }
    }
}

/// Persistent client storage interface for Ed25519 identity and paired host credentials.
pub trait CredentialStore: Send + Sync {
    fn load_identity(&self) -> Result<Option<IdentityKeypair>, ClientError>;
    fn save_identity(&self, id: &IdentityKeypair) -> Result<(), ClientError>;
    fn load_credential(&self, room_id: &str) -> Result<Option<ClientCredential>, ClientError>;
    fn save_credential(&self, cred: &ClientCredential) -> Result<(), ClientError>;
    fn remove_credential(&self, room_id: &str) -> Result<bool, ClientError>;
    fn list_credentials(&self) -> Result<Vec<ClientCredential>, ClientError>;

    /// Loads an existing identity keypair or generates and persists a new one.
    fn load_or_create_identity(&self) -> Result<IdentityKeypair, ClientError> {
        if let Some(id) = self.load_identity()? {
            return Ok(id);
        }
        let id = IdentityKeypair::generate();
        self.save_identity(&id)?;
        Ok(id)
    }
}

/// Persistent host-side `TrustStore` repository interface.
pub trait TrustStoreRepository: Send + Sync {
    fn load_trust_store(&self) -> Result<TrustStore, ClientError>;
    fn save_trust_store(&self, store: &TrustStore) -> Result<(), ClientError>;
}

/// In-memory `CredentialStore` suitable for unit/integration tests and ephemeral sessions.
#[derive(Default)]
pub struct InMemoryCredentialStore {
    identity: RwLock<Option<Zeroizing<[u8; 32]>>>,
    credentials: RwLock<HashMap<String, ClientCredential>>,
}

impl InMemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CredentialStore for InMemoryCredentialStore {
    fn load_identity(&self) -> Result<Option<IdentityKeypair>, ClientError> {
        let guard = self.identity.read().unwrap();
        Ok(guard.as_ref().map(|s| IdentityKeypair::from_secret_bytes(**s)))
    }

    fn save_identity(&self, id: &IdentityKeypair) -> Result<(), ClientError> {
        *self.identity.write().unwrap() = Some(Zeroizing::new(id.secret_bytes()));
        Ok(())
    }

    fn load_or_create_identity(&self) -> Result<IdentityKeypair, ClientError> {
        let mut guard = self.identity.write().unwrap();
        if let Some(ref s) = *guard {
            return Ok(IdentityKeypair::from_secret_bytes(**s));
        }
        let id = IdentityKeypair::generate();
        *guard = Some(Zeroizing::new(id.secret_bytes()));
        Ok(id)
    }

    fn load_credential(&self, room_id: &str) -> Result<Option<ClientCredential>, ClientError> {
        Ok(self.credentials.read().unwrap().get(room_id).cloned())
    }

    fn save_credential(&self, cred: &ClientCredential) -> Result<(), ClientError> {
        self.credentials
            .write()
            .unwrap()
            .insert(cred.room_id.clone(), cred.clone());
        Ok(())
    }

    fn remove_credential(&self, room_id: &str) -> Result<bool, ClientError> {
        Ok(self.credentials.write().unwrap().remove(room_id).is_some())
    }

    fn list_credentials(&self) -> Result<Vec<ClientCredential>, ClientError> {
        Ok(self.credentials.read().unwrap().values().cloned().collect())
    }
}

/// Atomic Postcard-encoded file-backed [`CredentialStore`].
pub struct FileCredentialStore {
    path: PathBuf,
    io_lock: RwLock<()>,
}

impl FileCredentialStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            io_lock: RwLock::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_state(&self) -> Result<PersistedCredentialState, ClientError> {
        if !self.path.exists() {
            return Ok(PersistedCredentialState {
                identity_secret: None,
                credentials: Vec::new(),
            });
        }
        let bytes = Zeroizing::new(
            fs::read(&self.path)
                .map_err(|e| ClientError::Storage(format!("failed to read {}: {e}", self.path.display())))?,
        );
        match postcard::take_from_bytes::<PersistedCredentialState>(&bytes) {
            Ok((state, [])) => Ok(state),
            primary => {
                // Seamless upgrade from v1.0.0 credential stores whose RelayEndpointConfig lacked `noise_pub`.
                if let Ok((legacy, [])) =
                    postcard::take_from_bytes::<LegacyPersistedCredentialStateV1>(&bytes)
                {
                    return Ok(legacy.into());
                }
                match primary {
                    Ok((_, rest)) if !rest.is_empty() => Err(ClientError::Storage(
                        "trailing bytes in credential store".into(),
                    )),
                    Err(e) => Err(ClientError::Storage(format!(
                        "corrupt credential store: {e}"
                    ))),
                    Ok((state, _)) => Ok(state),
                }
            }
        }
    }

    fn write_state(&self, state: &PersistedCredentialState) -> Result<(), ClientError> {
        let bytes = Zeroizing::new(
            postcard::to_allocvec(state)
                .map_err(|e| ClientError::Storage(format!("postcard encode error: {e}")))?,
        );
        atomic_write_file(&self.path, &bytes)
    }
}

impl CredentialStore for FileCredentialStore {
    fn load_identity(&self) -> Result<Option<IdentityKeypair>, ClientError> {
        let _guard = self.io_lock.read().unwrap();
        let state = self.read_state()?;
        Ok(state.identity_secret.map(IdentityKeypair::from_secret_bytes))
    }

    fn save_identity(&self, id: &IdentityKeypair) -> Result<(), ClientError> {
        let _guard = self.io_lock.write().unwrap();
        let mut state = self.read_state()?;
        state.identity_secret = Some(id.secret_bytes());
        self.write_state(&state)
    }

    fn load_or_create_identity(&self) -> Result<IdentityKeypair, ClientError> {
        let _guard = self.io_lock.write().unwrap();
        let mut state = self.read_state()?;
        if let Some(secret) = state.identity_secret {
            return Ok(IdentityKeypair::from_secret_bytes(secret));
        }
        let id = IdentityKeypair::generate();
        state.identity_secret = Some(id.secret_bytes());
        self.write_state(&state)?;
        Ok(id)
    }

    fn load_credential(&self, room_id: &str) -> Result<Option<ClientCredential>, ClientError> {
        let _guard = self.io_lock.read().unwrap();
        let state = self.read_state()?;
        Ok(state
            .credentials
            .iter()
            .find(|c| c.room_id == room_id)
            .cloned())
    }

    fn save_credential(&self, cred: &ClientCredential) -> Result<(), ClientError> {
        let _guard = self.io_lock.write().unwrap();
        let mut state = self.read_state()?;
        if let Some(existing) = state
            .credentials
            .iter_mut()
            .find(|c| c.room_id == cred.room_id)
        {
            *existing = cred.clone();
        } else {
            state.credentials.push(cred.clone());
        }
        self.write_state(&state)
    }

    fn remove_credential(&self, room_id: &str) -> Result<bool, ClientError> {
        let _guard = self.io_lock.write().unwrap();
        let mut state = self.read_state()?;
        let before = state.credentials.len();
        state.credentials.retain(|c| c.room_id != room_id);
        let removed = state.credentials.len() != before;
        if removed {
            self.write_state(&state)?;
        }
        Ok(removed)
    }

    fn list_credentials(&self) -> Result<Vec<ClientCredential>, ClientError> {
        let _guard = self.io_lock.read().unwrap();
        Ok(self.read_state()?.credentials.clone())
    }
}

/// In-memory [`TrustStoreRepository`].
#[derive(Default)]
pub struct InMemoryTrustStoreRepo {
    store: RwLock<TrustStore>,
}

impl InMemoryTrustStoreRepo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_store(store: TrustStore) -> Self {
        Self {
            store: RwLock::new(store),
        }
    }
}

impl TrustStoreRepository for InMemoryTrustStoreRepo {
    fn load_trust_store(&self) -> Result<TrustStore, ClientError> {
        Ok(self.store.read().unwrap().clone())
    }

    fn save_trust_store(&self, store: &TrustStore) -> Result<(), ClientError> {
        *self.store.write().unwrap() = store.clone();
        Ok(())
    }
}

/// Atomic Postcard-encoded file-backed [`TrustStoreRepository`].
pub struct FileTrustStoreRepo {
    path: PathBuf,
    io_lock: RwLock<()>,
}

impl FileTrustStoreRepo {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            io_lock: RwLock::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl TrustStoreRepository for FileTrustStoreRepo {
    fn load_trust_store(&self) -> Result<TrustStore, ClientError> {
        let _guard = self.io_lock.read().unwrap();
        if !self.path.exists() {
            return Ok(TrustStore::new());
        }
        let bytes = Zeroizing::new(
            fs::read(&self.path)
                .map_err(|e| ClientError::Storage(format!("failed to read {}: {e}", self.path.display())))?,
        );
        let (store, rest) = postcard::take_from_bytes::<TrustStore>(&bytes)
            .map_err(|e| ClientError::Storage(format!("corrupt trust store: {e}")))?;
        if !rest.is_empty() {
            return Err(ClientError::Storage("trailing bytes in trust store".into()));
        }
        Ok(store)
    }

    fn save_trust_store(&self, store: &TrustStore) -> Result<(), ClientError> {
        let _guard = self.io_lock.write().unwrap();
        let bytes = Zeroizing::new(
            postcard::to_allocvec(store)
                .map_err(|e| ClientError::Storage(format!("postcard encode error: {e}")))?,
        );
        atomic_write_file(&self.path, &bytes)
    }
}

fn create_private_dir_all(dir: &Path) -> Result<(), ClientError> {
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|e| {
        ClientError::Storage(format!(
            "failed to create directory {}: {e}",
            dir.display()
        ))
    })
}

/// Atomically writes `data` to `path` with private permissions (`0700` dir, `0600` file on Unix),
/// CSPRNG temp suffix, `sync_all`, rename, and Unix parent-directory `fsync`.
pub fn atomic_write_file(path: &Path, data: &[u8]) -> Result<(), ClientError> {
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let mut rnd = [0u8; 16];
    OsRng.fill_bytes(&mut rnd);
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("store"),
        std::process::id(),
        hex::encode(rnd)
    );
    let tmp_path = path.with_file_name(tmp_name);
    let write_res: Result<(), ClientError> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).map_err(|e| {
            ClientError::Storage(format!("failed to create {}: {e}", tmp_path.display()))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| {
                    ClientError::Storage(format!(
                        "failed to set 0600 permissions on {}: {e}",
                        tmp_path.display()
                    ))
                })?;
        }
        file.write_all(data).map_err(|e| {
            ClientError::Storage(format!("failed to write {}: {e}", tmp_path.display()))
        })?;
        file.sync_all().map_err(|e| {
            ClientError::Storage(format!("failed to sync {}: {e}", tmp_path.display()))
        })?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        ClientError::Storage(format!(
            "failed to rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let dir_path = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(dir) = fs::File::open(dir_path) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Loads a 32-byte Ed25519 host identity seed from `path`, or generates and atomically writes
/// a new one if the file does not exist (or is empty). Returns an error if a non-empty file is
/// corrupt rather than silently overwriting the host identity and breaking paired clients.
pub fn load_or_create_host_identity_file(path: &Path) -> Result<IdentityKeypair, ClientError> {
    if path.exists() {
        let raw = Zeroizing::new(fs::read(path).map_err(|e| {
            ClientError::Storage(format!("failed to read {}: {e}", path.display()))
        })?);
        if raw.len() == 32 {
            let mut arr = Zeroizing::new([0u8; 32]);
            arr.copy_from_slice(&raw);
            return Ok(IdentityKeypair::from_secret_bytes(*arr));
        }
        if !raw.is_empty() {
            return Err(ClientError::Storage(format!(
                "corrupt host identity file {}: expected 32 bytes, got {}",
                path.display(),
                raw.len()
            )));
        }
    }
    let id = IdentityKeypair::generate();
    let secret = Zeroizing::new(id.secret_bytes());
    atomic_write_file(path, secret.as_slice())?;
    Ok(id)
}

/// Persists a user's personal VPS `rp-cfg://v1/...` URI atomically to disk.
pub fn save_relay_config_uri(path: &Path, uri: &str) -> Result<RelayEndpointConfig, ClientError> {
    let trimmed = uri.trim();
    let cfg = RelayEndpointConfig::from_uri(trimmed)?;
    validate_endpoint_config(&cfg, false)?;
    atomic_write_file(path, trimmed.as_bytes())?;
    Ok(cfg)
}

/// Loads the persisted personal VPS `rp-cfg://v1/...` URI from disk if present.
pub fn load_relay_config_uri(path: &Path) -> Result<Option<(String, RelayEndpointConfig)>, ClientError> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| ClientError::Storage(format!("failed to read {}: {e}", path.display())))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let cfg = RelayEndpointConfig::from_uri(trimmed)?;
    Ok(Some((trimmed.to_owned(), cfg)))
}

/// Removes a persisted personal VPS URI file if present.
pub fn clear_relay_config_uri(path: &Path) -> Result<(), ClientError> {
    if path.exists() {
        fs::remove_file(path).map_err(|e| {
            ClientError::Storage(format!("failed to remove {}: {e}", path.display()))
        })?;
    }
    Ok(())
}

/// Validates a [`RelayEndpointConfig`] for session use (rejecting empty `relay_token` by default).
pub fn validate_endpoint_config(
    cfg: &RelayEndpointConfig,
    allow_empty_token_for_test: bool,
) -> Result<(), ClientError> {
    if cfg.is_noise_udp() {
        cfg.validate()?;
        if cfg.udp_addr().is_none() {
            return Err(ClientError::InvalidConfig(
                "Noise-UDP endpoint requires a host:port address".into(),
            ));
        }
    } else {
        normalize_and_validate_ws_url(cfg)?;
    }
    if !allow_empty_token_for_test && cfg.relay_token.trim().is_empty() {
        return Err(ClientError::InvalidConfig(
            "relay_token must not be empty".into(),
        ));
    }
    Ok(())
}

/// Session configuration for both client and host session engines.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub transport_mode: TransportMode,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub handshake_timeout: Duration,
    pub peer_wait_timeout: Duration,
    pub capabilities: ClientCapabilities,
    pub reconnect: ReconnectConfig,
    pub enable_lan_probe: bool,
    pub lan_listen_addr: Option<SocketAddr>,
    pub lan_include_loopback: bool,
    pub lan_direct_tls_sha256: Option<[u8; 32]>,
    pub lan_direct_server_name: Option<String>,
    pub lan_probe_timeout_ms: u64,
    pub lan_rtt_threshold_ms: u64,
    pub lan_allow_private_self_signed: bool,
    pub lan_upgrade_control: bool,
    pub allow_empty_token_for_test: bool,
    /// When `true` on Host, clients that possess the personal VPS `relay_token` (proven via
    /// HKDF-SHA256 derived enrollment secret) may enroll via `VPSKEY` without a 5-minute code,
    /// unless their `device_id` has been explicitly blocked/revoked in the Host `TrustStore`.
    pub allow_vps_key_auto_enroll: bool,
    /// Optional explicit `relay_token` used to derive the VPS-Key auto-enrollment secret on Host.
    /// When `None`, `HostSessionManager` automatically inherits the token from `HostTransportAcceptor::relay_token()`.
    pub vps_enroll_relay_token: Option<String>,
    /// Public RFC 5389 UDP STUN servers queried in parallel with self-hosted RPS STUN.
    pub stun_servers: Vec<String>,
    /// Optional initial `SessionModeConfig` sent right after authentication/open_media for
    /// read-only home live video preview sessions (`None` = normal `Interactive` session).
    pub initial_session_mode: Option<core_proto::SessionModeConfig>,
    /// Adaptive RS-FEC parity mode for unreliable UDP media datagrams (`NoiseUdp`).
    pub fec_mode: FecMode,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            transport_mode: TransportMode::Auto,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            heartbeat_timeout: DEFAULT_HEARTBEAT_TIMEOUT,
            handshake_timeout: Duration::from_secs(5),
            peer_wait_timeout: Duration::from_secs(15),
            capabilities: ClientCapabilities {
                supported_codecs: vec![VideoCodec::H264],
                screen_width: 1920,
                screen_height: 1080,
                refresh_hz: 60,
                dpi: 160,
            },
            reconnect: ReconnectConfig::default(),
            enable_lan_probe: true,
            lan_listen_addr: None,
            lan_include_loopback: false,
            lan_direct_tls_sha256: None,
            lan_direct_server_name: None,
            lan_probe_timeout_ms: DEFAULT_P2P_PROBE_TIMEOUT_MS,
            lan_rtt_threshold_ms: DEFAULT_P2P_RTT_THRESHOLD_MS,
            lan_allow_private_self_signed: true,
            lan_upgrade_control: true,
            allow_empty_token_for_test: false,
            allow_vps_key_auto_enroll: false,
            vps_enroll_relay_token: None,
            stun_servers: core_transport::default_stun_servers(),
            initial_session_mode: None,
            fec_mode: FecMode::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_credential_store_migrates_legacy_v1_state_without_data_loss() {
        let dir = std::env::temp_dir().join(format!(
            "relay_cred_legacy_test_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("credentials.postcard");

        let legacy_id = IdentityKeypair::generate();
        let legacy_state = LegacyPersistedCredentialStateV1 {
            identity_secret: Some(legacy_id.secret_bytes()),
            credentials: vec![LegacyClientCredentialV1 {
                room_id: "legacy-room-01".into(),
                host_id_pub: [0x11u8; 32],
                trust_secret: [0x22u8; 32],
                relay_config: LegacyRelayEndpointConfigV1 {
                    wss_url: "wss://relay.example.com:9443/v1/connect".into(),
                    quic_addr: Some("relay.example.com:9444".into()),
                    relay_token: "legacy-tok".into(),
                    tls_sha256: Some([0x33u8; 32]),
                    allow_insecure_local: false,
                },
                paired_at_sec: 1_700_000_000,
            }],
        };
        let encoded = postcard::to_allocvec(&legacy_state).unwrap();
        fs::write(&path, &encoded).unwrap();

        let store = FileCredentialStore::new(&path);
        let loaded_id = store.load_or_create_identity().unwrap();
        assert_eq!(loaded_id.public_bytes(), legacy_id.public_bytes());

        let creds = store.list_credentials().unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].room_id, "legacy-room-01");
        assert_eq!(creds[0].host_id_pub, [0x11u8; 32]);
        assert_eq!(creds[0].trust_secret, [0x22u8; 32]);
        assert_eq!(creds[0].relay_config.noise_pub, None);
        assert_eq!(creds[0].relay_config.tls_sha256, Some([0x33u8; 32]));
        assert_eq!(creds[0].paired_at_sec, 1_700_000_000);

        // Saving a new credential rewrites in the v1.1.0 schema preserving the migrated record.
        let mut second = creds[0].clone();
        second.room_id = "new-noise-room".into();
        second.relay_config.noise_pub = Some([0x44u8; 32]);
        store.save_credential(&second).unwrap();

        let reloaded = FileCredentialStore::new(&path).list_credentials().unwrap();
        assert_eq!(reloaded.len(), 2);
        assert!(reloaded.iter().any(|c| c.room_id == "legacy-room-01" && c.relay_config.noise_pub.is_none()));
        assert!(reloaded.iter().any(|c| c.room_id == "new-noise-room" && c.relay_config.noise_pub == Some([0x44u8; 32])));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_identity_file_errors_on_corrupt_non_empty_and_preserves_contents() {
        let dir = std::env::temp_dir().join(format!(
            "relay_host_id_test_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("host_id.key");

        let created = load_or_create_host_identity_file(&path).unwrap();
        let reloaded = load_or_create_host_identity_file(&path).unwrap();
        assert_eq!(created.public_bytes(), reloaded.public_bytes());

        let corrupt = b"corrupt-short-key";
        fs::write(&path, corrupt).unwrap();
        assert!(load_or_create_host_identity_file(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), corrupt);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_credential_store_load_or_create_identity_is_race_free() {
        let dir = std::env::temp_dir().join(format!(
            "relay_cred_race_test_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let _ = fs::create_dir_all(&dir);
        let store = std::sync::Arc::new(FileCredentialStore::new(dir.join("creds.postcard")));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let s = std::sync::Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                s.load_or_create_identity().unwrap().public_bytes()
            }));
        }
        let pubs: Vec<[u8; 32]> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for p in &pubs[1..] {
            assert_eq!(p, &pubs[0]);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
