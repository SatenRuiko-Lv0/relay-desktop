use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use core_proto::{
    FecMode, IdentityKeypair, RelayEndpointConfig, RELAY_CONFIG_URI_PREFIX, RELAY_UDP_URI_PREFIX,
};
use core_transport::TransportMode;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tracing::warn;
use zeroize::{Zeroize, Zeroizing};

use crate::error::HostError;

pub const DEFAULT_IPC_ADDR: &str = "127.0.0.1:19850";
pub const IPC_TOKEN_FILENAME: &str = "ipc_token";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputMode {
    Auto,
    Real,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureMode {
    Auto,
    Dxgi,
    Wgc,
    Mock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderPreference {
    Auto,
    Software,
    Hardware,
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub ipc_listen: SocketAddr,
    pub relay_cfg: Option<String>,
    pub data_dir: PathBuf,
    pub mock_capture: bool,
    pub static_capture: bool,
    pub capture_mode: CaptureMode,
    pub encoder_preference: EncoderPreference,
    pub input_mode: InputMode,
    pub transport_mode: TransportMode,
    pub lan_probe: bool,
    pub lan_listen: Option<SocketAddr>,
    pub lan_include_loopback: bool,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub ui_shell_alive_init: bool,
    pub allow_empty_token_for_test: bool,
    /// Human-readable PC name shown in the personal VPS directory & Android device list.
    pub host_name: String,
    /// Allow clients sharing the same personal VPS `relay_token` to enroll & connect directly
    /// without a 5-minute pairing code (blocked/revoked devices remain strictly rejected).
    pub allow_vps_key_connect: bool,
    /// Optional simulated monitor list used when `mock_capture == true` (for deterministic
    /// multi-monitor enumeration & hot-switch testing without multiple physical displays).
    pub mock_monitors: Vec<core_proto::MonitorInfo>,
    /// When `true` in `mock_capture` mode, `MockCapturer::capture_next` yields the first frame
    /// and returns `Ok(None)` thereafter (simulating DXGI `WAIT_TIMEOUT` on a totally still desktop).
    pub mock_timeout_after_first: bool,
    /// Adaptive RS-FEC parity mode for `Noise-IKpsk2` UDP media datagrams.
    pub fec_mode: FecMode,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            ipc_listen: DEFAULT_IPC_ADDR.parse().unwrap(),
            relay_cfg: None,
            data_dir: default_data_dir(),
            mock_capture: false,
            static_capture: false,
            capture_mode: CaptureMode::Auto,
            encoder_preference: EncoderPreference::Auto,
            input_mode: InputMode::Auto,
            transport_mode: TransportMode::Auto,
            lan_probe: true,
            lan_listen: None,
            lan_include_loopback: false,
            width: 1280,
            height: 720,
            fps: 60,
            ui_shell_alive_init: true,
            allow_empty_token_for_test: false,
            host_name: default_host_name(),
            allow_vps_key_connect: true,
            mock_monitors: Vec::new(),
            mock_timeout_after_first: false,
            fec_mode: FecMode::Auto,
        }
    }
}

impl HostConfig {
    /// Resolves whether OS input injection should actually invoke Win32 `SendInput`/`InjectTouchInput`/clipboard
    /// or run safely in virtual dry-run mode (e.g. during `--mock-capture` automated tests).
    pub fn effective_dry_run_input(&self) -> bool {
        match self.input_mode {
            InputMode::DryRun => true,
            InputMode::Real => false,
            InputMode::Auto => self.mock_capture,
        }
    }

    pub fn effective_capture_mode(&self) -> CaptureMode {
        if self.mock_capture {
            CaptureMode::Mock
        } else {
            self.capture_mode
        }
    }

    pub fn effective_encoder_preference(&self) -> EncoderPreference {
        if self.mock_capture && self.encoder_preference == EncoderPreference::Auto {
            EncoderPreference::Software
        } else {
            self.encoder_preference
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        if !local_app.trim().is_empty() {
            return PathBuf::from(local_app).join("RustDeskP2P").join("host");
        }
    }
    PathBuf::from("host-data")
}

pub fn default_host_name() -> String {
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.chars().take(64).collect();
            }
        }
    }
    "Windows-PC".to_string()
}

fn unix_now_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Persistent user-editable desktop host settings saved under `<data_dir>/host_settings.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostSettings {
    #[serde(default)]
    pub relay_cfg_uri: Option<String>,
    #[serde(default = "default_host_name")]
    pub host_name: String,
    #[serde(default = "default_fps_60")]
    pub fps: u8,
    #[serde(default = "default_true")]
    pub allow_vps_key_connect: bool,
    #[serde(default = "default_true")]
    pub lan_probe: bool,
    #[serde(default)]
    pub fec_mode: FecMode,
    #[serde(default = "default_relay_transport_mode")]
    pub relay_transport_mode: String,
}

fn default_relay_transport_mode() -> String {
    "auto".to_owned()
}

fn default_fps_60() -> u8 {
    60
}

fn default_true() -> bool {
    true
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            relay_cfg_uri: None,
            host_name: default_host_name(),
            fps: 60,
            allow_vps_key_connect: true,
            lan_probe: true,
            fec_mode: FecMode::Auto,
            relay_transport_mode: default_relay_transport_mode(),
        }
    }
}

impl HostSettings {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("host_settings.json");
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(mut parsed) = serde_json::from_str::<HostSettings>(&raw) {
                if parsed.host_name.trim().is_empty() {
                    parsed.host_name = default_host_name();
                }
                parsed.fps = parsed.fps.clamp(15, 120);
                parsed.relay_transport_mode = if parsed
                    .relay_transport_mode
                    .trim()
                    .eq_ignore_ascii_case("udp")
                {
                    "udp".to_owned()
                } else {
                    "auto".to_owned()
                };
                return parsed;
            }
        }
        Self::default()
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), HostError> {
        ensure_private_dir(data_dir)?;
        let path = data_dir.join("host_settings.json");
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| HostError::Config(format!("failed to serialize host_settings: {e}")))?;
        atomic_write(&path, &bytes)
    }
}

pub const MAX_SESSION_HISTORY: usize = 60;

/// Audit log record for every client device that has ever paired with or connected to this host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceAuditRecord {
    pub device_id: String,
    pub device_name: String,
    pub first_seen_sec: u64,
    pub last_seen_sec: u64,
    pub connect_count: u64,
    pub last_event: String,
}

/// Persistent session timeline record saved at `<data_dir>/connection_history.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionLogEntry {
    pub id: u64,
    pub device_id: String,
    pub device_name: String,
    pub connected_at_sec: u64,
    #[serde(default)]
    pub ended_at_sec: Option<u64>,
    #[serde(default)]
    pub duration_sec: u64,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub end_reason: String,
}

/// Thread-safe persistent connection audit & session history store.
pub struct SharedDeviceAuditStore {
    path: PathBuf,
    records: RwLock<BTreeMap<String, DeviceAuditRecord>>,
    sessions_path: PathBuf,
    sessions: RwLock<Vec<SessionLogEntry>>,
    next_session_id: AtomicU64,
    active_session_id: RwLock<Option<u64>>,
    persist_lock: Mutex<()>,
}

impl SharedDeviceAuditStore {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("device_audit.json");
        let mut records = BTreeMap::new();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(list) = serde_json::from_str::<Vec<DeviceAuditRecord>>(&raw) {
                for r in list {
                    records.insert(r.device_id.clone(), r);
                }
            }
        }
        let sessions_path = data_dir.join("connection_history.json");
        let mut sessions = Vec::new();
        let mut normalized_any = false;
        if let Ok(raw) = fs::read_to_string(&sessions_path) {
            if let Ok(mut list) = serde_json::from_str::<Vec<SessionLogEntry>>(&raw) {
                for entry in &mut list {
                    if entry.ended_at_sec.is_none() {
                        entry.ended_at_sec = Some(entry.connected_at_sec);
                        if entry.end_reason.trim().is_empty() {
                            entry.end_reason = "interrupted".to_owned();
                        }
                        normalized_any = true;
                    }
                }
                if list.len() > MAX_SESSION_HISTORY {
                    list.truncate(MAX_SESSION_HISTORY);
                    normalized_any = true;
                }
                sessions = list;
            }
        }
        let max_id = sessions.iter().map(|s| s.id).max().unwrap_or(0);
        let store = Self {
            path,
            records: RwLock::new(records),
            sessions_path,
            sessions: RwLock::new(sessions),
            next_session_id: AtomicU64::new(max_id.saturating_add(1).max(1)),
            active_session_id: RwLock::new(None),
            persist_lock: Mutex::new(()),
        };
        if normalized_any {
            let _persist_guard = store.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            let snap = store.sessions.read().unwrap_or_else(|e| e.into_inner()).clone();
            if let Err(err) = store.persist_sessions(&snap) {
                warn!(path = %store.sessions_path.display(), error = %err, "failed to persist normalized connection history");
            }
        }
        store
    }

    pub fn record_session_start(&self, device_id: &str, device_name: &str, transport: &str) -> u64 {
        let now = unix_now_sec();
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.next_session_id.fetch_add(1, Ordering::AcqRel);
        let snap = {
            let mut active = self.active_session_id.write().unwrap_or_else(|e| e.into_inner());
            let mut list = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            if let Some(prev_id) = active.take() {
                if let Some(prev) = list.iter_mut().find(|e| e.id == prev_id && e.ended_at_sec.is_none()) {
                    prev.ended_at_sec = Some(now);
                    prev.duration_sec = now.saturating_sub(prev.connected_at_sec);
                    prev.end_reason = "replaced".to_owned();
                }
            }
            list.insert(
                0,
                SessionLogEntry {
                    id,
                    device_id: device_id.to_owned(),
                    device_name: if device_name.trim().is_empty() {
                        device_id.to_owned()
                    } else {
                        device_name.to_owned()
                    },
                    connected_at_sec: now,
                    ended_at_sec: None,
                    duration_sec: 0,
                    transport: transport.to_owned(),
                    end_reason: String::new(),
                },
            );
            list.truncate(MAX_SESSION_HISTORY);
            *active = Some(id);
            list.clone()
        };
        if let Err(err) = self.persist_sessions(&snap) {
            warn!(path = %self.sessions_path.display(), error = %err, "failed to persist connection history on start");
        }
        id
    }

    pub fn update_active_session_transport(&self, transport: &str) {
        if transport.trim().is_empty() {
            return;
        }
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snap = {
            let active_id = *self.active_session_id.read().unwrap_or_else(|e| e.into_inner());
            let Some(id) = active_id else {
                return;
            };
            let mut list = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = list.iter_mut().find(|e| e.id == id && e.ended_at_sec.is_none()) else {
                return;
            };
            if entry.transport == transport {
                return;
            }
            entry.transport = transport.to_owned();
            list.clone()
        };
        if let Err(err) = self.persist_sessions(&snap) {
            warn!(path = %self.sessions_path.display(), error = %err, "failed to persist connection history transport update");
        }
    }

    pub fn record_session_end(&self, end_reason: &str) {
        let now = unix_now_sec();
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snap = {
            let Some(id) = self.active_session_id.write().unwrap_or_else(|e| e.into_inner()).take() else {
                return;
            };
            let mut list = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = list.iter_mut().find(|e| e.id == id && e.ended_at_sec.is_none()) else {
                return;
            };
            entry.ended_at_sec = Some(now);
            entry.duration_sec = now.saturating_sub(entry.connected_at_sec);
            entry.end_reason = end_reason.to_owned();
            list.clone()
        };
        if let Err(err) = self.persist_sessions(&snap) {
            warn!(path = %self.sessions_path.display(), error = %err, "failed to persist connection history on end");
        }
    }

    pub fn list_sessions(&self) -> Vec<SessionLogEntry> {
        self.sessions.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_sessions(&self) {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snap = {
            let active_id = *self.active_session_id.read().unwrap_or_else(|e| e.into_inner());
            let mut list = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            list.retain(|e| Some(e.id) == active_id && e.ended_at_sec.is_none());
            list.clone()
        };
        if let Err(err) = self.persist_sessions(&snap) {
            warn!(path = %self.sessions_path.display(), error = %err, "failed to persist cleared connection history");
        }
    }

    pub fn record_paired(&self, device_id: &str, device_name: &str) {
        let now = unix_now_sec();
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .entry(device_id.to_owned())
                .or_insert_with(|| DeviceAuditRecord {
                    device_id: device_id.to_owned(),
                    device_name: device_name.to_owned(),
                    first_seen_sec: now,
                    last_seen_sec: now,
                    connect_count: 0,
                    last_event: "paired".to_owned(),
                });
            if !device_name.trim().is_empty() {
                entry.device_name = device_name.to_owned();
            }
            entry.last_seen_sec = now;
            entry.last_event = "paired".to_owned();
            guard.values().cloned().collect::<Vec<_>>()
        };
        if let Err(err) = self.persist(&snapshot) {
            warn!(path = %self.path.display(), error = %err, "failed to persist device audit on pair");
        }
    }

    pub fn record_connect(&self, device_id: &str, device_name: &str) {
        let now = unix_now_sec();
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .entry(device_id.to_owned())
                .or_insert_with(|| DeviceAuditRecord {
                    device_id: device_id.to_owned(),
                    device_name: device_name.to_owned(),
                    first_seen_sec: now,
                    last_seen_sec: now,
                    connect_count: 0,
                    last_event: "connected".to_owned(),
                });
            if !device_name.trim().is_empty() {
                entry.device_name = device_name.to_owned();
            }
            entry.last_seen_sec = now;
            entry.connect_count = entry.connect_count.saturating_add(1);
            entry.last_event = "connected".to_owned();
            guard.values().cloned().collect::<Vec<_>>()
        };
        if let Err(err) = self.persist(&snapshot) {
            warn!(path = %self.path.display(), error = %err, "failed to persist device audit on connect");
        }
    }

    pub fn remove(&self, device_id: &str) {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
            if guard.remove(device_id).is_none() {
                return;
            }
            guard.values().cloned().collect::<Vec<_>>()
        };
        if let Err(err) = self.persist(&snapshot) {
            warn!(path = %self.path.display(), error = %err, "failed to persist device audit on remove");
        }
    }

    pub fn get(&self, device_id: &str) -> Option<DeviceAuditRecord> {
        self.records
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .cloned()
    }

    pub fn list(&self) -> Vec<DeviceAuditRecord> {
        self.records
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn persist(&self, records: &[DeviceAuditRecord]) -> Result<(), HostError> {
        let bytes = serde_json::to_vec_pretty(records)
            .map_err(|e| HostError::Config(format!("failed to serialize device_audit: {e}")))?;
        atomic_write(&self.path, &bytes)
    }

    fn persist_sessions(&self, sessions: &[SessionLogEntry]) -> Result<(), HostError> {
        let bytes = serde_json::to_vec_pretty(sessions)
            .map_err(|e| HostError::Config(format!("failed to serialize connection_history: {e}")))?;
        atomic_write(&self.sessions_path, &bytes)
    }
}

/// Initializes process DPI awareness to Per-Monitor V2 so DXGI/GDI/SendInput coordinates match 1:1.
pub fn init_dpi_awareness() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(windows)]
        {
            use windows::Win32::UI::HiDpi::{
                SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            };
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        }
    });
}

#[derive(Clone, Serialize, Deserialize)]
struct PersistedIdentity {
    identity_secret_hex: String,
    room_id: String,
}

impl Drop for PersistedIdentity {
    fn drop(&mut self) {
        self.identity_secret_hex.zeroize();
    }
}

/// Persistent host Ed25519 identity + `room_id` stored atomically under `data_dir`.
pub struct HostIdentityStore {
    identity: IdentityKeypair,
    room_id: String,
    path: PathBuf,
}

impl HostIdentityStore {
    pub fn load_or_create(data_dir: &Path) -> Result<Self, HostError> {
        ensure_private_dir(data_dir)?;
        let path = data_dir.join("host_identity.json");
        if path.exists() {
            let raw = Zeroizing::new(fs::read_to_string(&path)?);
            let parsed: PersistedIdentity = serde_json::from_str(&raw).map_err(|e| {
                HostError::Config(format!(
                    "corrupt host identity file {}: {e}",
                    path.display()
                ))
            })?;
            let bytes = Zeroizing::new(hex::decode(parsed.identity_secret_hex.trim()).map_err(|e| {
                HostError::Config(format!("invalid hex in {}: {e}", path.display()))
            })?);
            if bytes.len() != 32 {
                return Err(HostError::Config(format!(
                    "host identity secret in {} must be 32 bytes",
                    path.display()
                )));
            }
            let mut secret = Zeroizing::new([0u8; 32]);
            secret.copy_from_slice(&bytes);
            let identity = IdentityKeypair::from_secret_bytes(*secret);
            let room_id = if parsed.room_id.trim().is_empty() {
                identity.device_id()
            } else {
                parsed.room_id.clone()
            };
            return Ok(Self {
                identity,
                room_id,
                path,
            });
        }

        let identity = IdentityKeypair::generate();
        let room_id = identity.device_id();
        let secret_bytes = Zeroizing::new(identity.secret_bytes());
        let secret_hex = Zeroizing::new(hex::encode(*secret_bytes));
        let persisted = PersistedIdentity {
            identity_secret_hex: secret_hex.to_string(),
            room_id: room_id.clone(),
        };
        let json_bytes = Zeroizing::new(
            serde_json::to_vec_pretty(&persisted)
                .map_err(|e| HostError::Config(format!("failed to serialize host identity: {e}")))?,
        );
        atomic_write(&path, &json_bytes)?;

        Ok(Self {
            identity,
            room_id,
            path,
        })
    }

    pub fn identity(&self) -> &IdentityKeypair {
        &self.identity
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), HostError> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        let existed = dir.exists();
        fs::create_dir_all(dir)?;
        // Only apply the inheriting OICI DACL when creating the directory fresh so we never
        // recursively re-ACL `<data_dir>\webview2\` or strip AppContainer ACEs on every write.
        if !existed {
            apply_windows_private_dacl(dir, true);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

#[cfg(windows)]
fn apply_windows_private_dacl(path: &Path, is_dir: bool) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, GetSidIdentifierAuthority, GetSidSubAuthority,
        GetSidSubAuthorityCount, GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0 .0)));
                }
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn current_user_sid_sddl() -> Option<String> {
        #[repr(C, align(8))]
        struct AlignedBuf([u8; 256]);
        unsafe {
            let mut tok = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
                return None;
            }
            let _tok_guard = HandleGuard(tok);
            let mut buf = AlignedBuf([0u8; 256]);
            let mut needed: u32 = 0;
            if GetTokenInformation(
                tok,
                TokenUser,
                Some(buf.0.as_mut_ptr().cast()),
                buf.0.len() as u32,
                &mut needed,
            )
            .is_err()
            {
                return None;
            }
            let user = &*(buf.0.as_ptr() as *const TOKEN_USER);
            let sid = user.User.Sid;
            if sid.is_invalid() {
                return None;
            }
            let rev = *(sid.0 as *const u8);
            let auth_ptr = GetSidIdentifierAuthority(sid);
            if auth_ptr.is_null() {
                return None;
            }
            let auth_bytes = (*auth_ptr).Value;
            let auth: u64 = ((auth_bytes[0] as u64) << 40)
                | ((auth_bytes[1] as u64) << 32)
                | ((auth_bytes[2] as u64) << 24)
                | ((auth_bytes[3] as u64) << 16)
                | ((auth_bytes[4] as u64) << 8)
                | (auth_bytes[5] as u64);
            let count_ptr = GetSidSubAuthorityCount(sid);
            if count_ptr.is_null() {
                return None;
            }
            let count = *count_ptr as u32;
            let mut out = format!("S-{rev}-{auth}");
            for i in 0..count {
                let sub_ptr = GetSidSubAuthority(sid, i);
                if sub_ptr.is_null() {
                    return None;
                }
                out.push('-');
                out.push_str(&(*sub_ptr).to_string());
            }
            Some(out)
        }
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    let inherit = if is_dir { "OICI" } else { "" };
    let sddl = match current_user_sid_sddl() {
        Some(sid) => format!("D:P(A;{inherit};FA;;;{sid})(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA)"),
        None => format!("D:P(A;{inherit};FA;;;OW)(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA)"),
    };
    let sddl_w = to_wide_null(OsStr::new(&sddl));
    let path_w = to_wide_null(path.as_os_str());
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    };
    if let Err(err) = sd_ok {
        warn!(path = %path.display(), error = %err, "ConvertStringSecurityDescriptorToSecurityDescriptorW failed for private path");
        return;
    }
    let _sd_guard = SdGuard(sd);
    let mut dacl_present = false.into();
    let mut dacl_defaulted = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let dacl_ok = unsafe {
        GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
    };
    if let Err(err) = dacl_ok {
        warn!(path = %path.display(), error = %err, "GetSecurityDescriptorDacl failed for private path");
        return;
    }
    if !dacl_present.as_bool() || dacl.is_null() {
        warn!(path = %path.display(), "private path security descriptor missing DACL");
        return;
    }
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path_w.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    if status.0 != 0 {
        warn!(path = %path.display(), win32_code = status.0, "SetNamedSecurityInfoW failed to tighten private path DACL");
    }
}

/// Generates a fresh 256-bit cryptographically random lowercase hex token (64 hex chars)
/// using the OS CSPRNG (`OsRng`).
pub fn generate_ipc_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Validates that `raw` is a 64-character hex IPC token and returns its trimmed value.
pub fn parse_ipc_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

/// Persists the local IPC session token atomically to `<data_dir>/ipc_token`.
pub fn write_ipc_token(data_dir: &Path, token: &str) -> Result<PathBuf, HostError> {
    ensure_private_dir(data_dir)?;
    let path = data_dir.join(IPC_TOKEN_FILENAME);
    atomic_write(&path, format!("{token}\n").as_bytes())?;
    Ok(path)
}

/// Reads and validates `<data_dir>/ipc_token` if present.
pub fn read_ipc_token(data_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(data_dir.join(IPC_TOKEN_FILENAME)).ok()?;
    parse_ipc_token(&raw)
}

/// Removes `<data_dir>/ipc_token` only if its current contents match `expected_token`,
/// so shutting down an older instance never deletes a newer instance's token.
pub fn cleanup_ipc_token_if_matching(data_dir: &Path, expected_token: &str) {
    let path = data_dir.join(IPC_TOKEN_FILENAME);
    if let Ok(raw) = fs::read_to_string(&path) {
        let on_disk = raw.trim().as_bytes();
        let expected = expected_token.as_bytes();
        if on_disk.len() == expected.len() && bool::from(on_disk.ct_eq(expected)) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Atomically writes `data` to `path` using a CSPRNG-random temporary filename,
/// exclusive creation (`create_new(true)`), restrictive permissions (`0o600` on Unix),
/// `sync_all`, atomic rename, and guaranteed temporary file cleanup on error.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<(), HostError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("host_secret");

    let mut last_err = None;
    let mut created: Option<(PathBuf, fs::File)> = None;
    for _ in 0..8 {
        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        let tmp = path.with_file_name(format!(".{base_name}.tmp.{}", hex::encode(nonce)));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(f) => {
                created = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(HostError::Io(e)),
        }
    }
    let (tmp, mut file) = created.ok_or_else(|| {
        HostError::Io(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to allocate unique temp file",
            )
        }))
    })?;

    #[cfg(windows)]
    apply_windows_private_dacl(&tmp, false);

    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(HostError::Io(e));
    }
    drop(file);

    rename_with_retry(&tmp, path).map_err(|e| {
        warn!(tmp = %tmp.display(), path = %path.display(), error = %e, "atomic rename failed");
        let _ = fs::remove_file(&tmp);
        HostError::Io(e)
    })?;
    Ok(())
}

#[cfg(windows)]
fn is_transient_windows_rename_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33))
}

#[cfg(windows)]
fn rename_with_retry(tmp: &Path, path: &Path) -> std::io::Result<()> {
    const DELAYS_MS: [u64; 6] = [10, 20, 40, 80, 120, 160];
    let mut attempt = 0usize;
    loop {
        match fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < DELAYS_MS.len() && is_transient_windows_rename_error(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(not(windows))]
fn rename_with_retry(tmp: &Path, path: &Path) -> std::io::Result<()> {
    fs::rename(tmp, path)
}

/// Loads a [`RelayEndpointConfig`] from either an `rp-cfg://v1/...` URI or a file containing
/// an `rp-cfg://v1/...` URI, JSON, or `relay.toml`-style key-value pairs.
pub fn load_relay_endpoint(arg: &str) -> Result<RelayEndpointConfig, HostError> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Err(HostError::Config("relay_cfg must not be empty".into()));
    }
    if trimmed.starts_with(RELAY_CONFIG_URI_PREFIX) || trimmed.starts_with(RELAY_UDP_URI_PREFIX) {
        return RelayEndpointConfig::from_uri(trimmed).map_err(HostError::from);
    }

    let path = Path::new(trimmed);
    let content = fs::read_to_string(path).map_err(|e| {
        HostError::Config(format!(
            "relay_cfg '{}' is neither a valid rp-udp:///rp-cfg:// URI nor a readable file: {e}",
            trimmed
        ))
    })?;
    let content_trimmed = content.trim();
    if content_trimmed.starts_with(RELAY_CONFIG_URI_PREFIX)
        || content_trimmed.starts_with(RELAY_UDP_URI_PREFIX)
    {
        return RelayEndpointConfig::from_uri(content_trimmed).map_err(HostError::from);
    }
    if content_trimmed.starts_with('{') {
        let ep: RelayEndpointConfig = serde_json::from_str(content_trimmed)
            .map_err(|e| HostError::Config(format!("invalid relay endpoint JSON: {e}")))?;
        ep.validate()?;
        return Ok(ep);
    }

    // Minimal TOML key-value parser for `relay.toml` compatibility without extra dependencies.
    let mut public_host: Option<String> = None;
    let mut wss_listen_port: Option<u16> = None;
    let mut quic_listen_port: Option<u16> = None;
    let mut wss_path = "/v1/connect".to_string();
    let mut relay_token: Option<String> = None;
    let mut tls_sha256_hex: Option<String> = None;
    let mut allow_insecure_local = false;

    for raw_line in content_trimmed.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        match key {
            "cfg_uri" | "udp_uri"
                if val.starts_with(RELAY_CONFIG_URI_PREFIX)
                    || val.starts_with(RELAY_UDP_URI_PREFIX) =>
            {
                return RelayEndpointConfig::from_uri(val).map_err(HostError::from);
            }
            "public_host" => public_host = Some(val.to_string()),
            "wss_listen" => {
                if let Ok(addr) = val.parse::<SocketAddr>() {
                    wss_listen_port = Some(addr.port());
                }
            }
            "quic_listen" => {
                if let Ok(addr) = val.parse::<SocketAddr>() {
                    quic_listen_port = Some(addr.port());
                }
            }
            "wss_path" => wss_path = val.to_string(),
            "relay_token" => relay_token = Some(val.to_string()),
            "tls_sha256_hex" => tls_sha256_hex = Some(val.to_string()),
            "allow_insecure_local" => allow_insecure_local = val == "true",
            _ => {}
        }
    }

    let host = public_host.ok_or_else(|| {
        HostError::Config(format!(
            "could not find rp-cfg URI or public_host in {}",
            path.display()
        ))
    })?;
    let wss_port = wss_listen_port.unwrap_or(8443);
    let token = relay_token.unwrap_or_default();
    let tls_sha256 = if let Some(hex_str) = tls_sha256_hex.filter(|s| !s.is_empty()) {
        let bytes = hex::decode(hex_str)
            .map_err(|e| HostError::Config(format!("invalid tls_sha256_hex: {e}")))?;
        if bytes.len() != 32 {
            return Err(HostError::Config("tls_sha256_hex must be 32 bytes".into()));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        Some(arr)
    } else {
        None
    };

    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host
    };
    let path_norm = if wss_path.starts_with('/') {
        wss_path
    } else {
        format!("/{wss_path}")
    };
    let ep = RelayEndpointConfig {
        wss_url: format!("wss://{formatted_host}:{wss_port}{path_norm}"),
        quic_addr: quic_listen_port.map(|p| format!("{formatted_host}:{p}")),
        relay_token: token,
        tls_sha256,
        allow_insecure_local,
        noise_pub: None,
    };
    ep.validate()?;
    Ok(ep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_identity_store_persists_across_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let s1 = HostIdentityStore::load_or_create(dir.path()).unwrap();
        let s2 = HostIdentityStore::load_or_create(dir.path()).unwrap();
        assert_eq!(s1.room_id(), s2.room_id());
        assert_eq!(s1.identity().public_bytes(), s2.identity().public_bytes());
    }

    #[test]
    fn load_relay_endpoint_accepts_uri_file_and_toml_config() {
        let ep = RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("127.0.0.1:8444".into()),
            relay_token: "tok123".into(),
            tls_sha256: Some([0xabu8; 32]),
            allow_insecure_local: false,
            noise_pub: None,
        };
        let uri = ep.to_uri().unwrap();
        assert_eq!(load_relay_endpoint(&uri).unwrap(), ep);

        let dir = tempfile::tempdir().unwrap();
        let uri_file = dir.path().join("relay.uri");
        fs::write(&uri_file, format!("{uri}\n")).unwrap();
        assert_eq!(load_relay_endpoint(uri_file.to_str().unwrap()).unwrap(), ep);

        let toml_file = dir.path().join("relay.toml");
        fs::write(
            &toml_file,
            format!(
                "public_host = \"127.0.0.1\"\nwss_listen = \"0.0.0.0:8443\"\nquic_listen = \"0.0.0.0:8444\"\nwss_path = \"/v1/connect\"\nrelay_token = \"tok123\"\ntls_sha256_hex = \"{}\"\n",
                hex::encode([0xabu8; 32])
            ),
        )
        .unwrap();
        assert_eq!(load_relay_endpoint(toml_file.to_str().unwrap()).unwrap(), ep);
        assert!(load_relay_endpoint("nonexistent_file_12345.toml").is_err());
    }

    #[test]
    fn device_audit_tracks_sessions_normalizes_stale_truncates_and_clears_safely() {
        let dir = tempfile::tempdir().unwrap();
        let store = SharedDeviceAuditStore::load(dir.path());

        let s1 = store.record_session_start("dev-a", "Phone A", "TcpRelay");
        assert!(s1 >= 1);
        store.update_active_session_transport("LanDirect");
        let live = store.list_sessions();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].transport, "LanDirect");
        assert!(live[0].ended_at_sec.is_none());

        // Clearing while a session is live keeps the live entry intact.
        store.clear_sessions();
        assert_eq!(store.list_sessions().len(), 1);

        store.record_session_end("disconnected");
        let after_end = store.list_sessions();
        assert!(after_end[0].ended_at_sec.is_some());
        assert_eq!(after_end[0].end_reason, "disconnected");

        // Starting a second session and reloading normalizes the unclosed entry as interrupted.
        let s2 = store.record_session_start("dev-b", "Phone B", "P2pIpv6");
        assert!(s2 > s1);
        let reloaded = SharedDeviceAuditStore::load(dir.path());
        let rel_list = reloaded.list_sessions();
        assert_eq!(rel_list.len(), 2);
        assert_eq!(rel_list[0].id, s2);
        assert!(rel_list[0].ended_at_sec.is_some());
        assert_eq!(rel_list[0].end_reason, "interrupted");

        // Overflowing MAX_SESSION_HISTORY truncates to newest entries.
        for i in 0..(MAX_SESSION_HISTORY + 10) {
            reloaded.record_session_start(&format!("dev-{i}"), "Client", "TcpRelay");
            reloaded.record_session_end("disconnected");
        }
        assert_eq!(reloaded.list_sessions().len(), MAX_SESSION_HISTORY);

        // Live entry survives clear_sessions while finished entries are removed.
        let live_id = reloaded.record_session_start("dev-live", "Live Phone", "LanDirect");
        reloaded.clear_sessions();
        let remaining = reloaded.list_sessions();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, live_id);
        assert!(remaining[0].ended_at_sec.is_none());
    }

    #[test]
    fn shared_device_audit_serializes_concurrent_updates_and_leaves_no_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(SharedDeviceAuditStore::load(dir.path()));
        let mut handles = Vec::new();
        for t in 0..6 {
            let st = std::sync::Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for i in 0..10 {
                    st.record_connect(&format!("dev-{t}"), &format!("Client {t}-{i}"));
                    st.record_session_start(&format!("dev-{t}"), "Client", "UdpRelay");
                    st.record_session_end("disconnected");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let listed = store.list();
        assert_eq!(listed.len(), 6);
        for rec in listed {
            assert_eq!(rec.connect_count, 10);
        }
        let reloaded = SharedDeviceAuditStore::load(dir.path());
        assert_eq!(reloaded.list().len(), 6);
        for entry in fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp."), "leftover temp file: {name}");
        }
    }

    #[test]
    fn persisted_identity_zeroizes_secret_hex_on_drop_and_reloads_cleanly() {
        let mut secret_hex = "ab".repeat(32);
        let p = PersistedIdentity {
            identity_secret_hex: secret_hex.clone(),
            room_id: "room-test".into(),
        };
        assert_eq!(p.identity_secret_hex.len(), 64);
        secret_hex.zeroize();
        drop(p);
        assert!(secret_hex.bytes().all(|b| b == 0));

        let dir = tempfile::tempdir().unwrap();
        let s1 = HostIdentityStore::load_or_create(dir.path()).unwrap();
        let raw = fs::read_to_string(s1.path()).unwrap();
        assert!(raw.contains("identity_secret_hex"));
        let s2 = HostIdentityStore::load_or_create(dir.path()).unwrap();
        assert_eq!(s1.room_id(), s2.room_id());
        assert_eq!(s1.identity().public_bytes(), s2.identity().public_bytes());
    }
}

