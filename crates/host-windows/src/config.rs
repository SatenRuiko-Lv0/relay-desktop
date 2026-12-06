use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Once;

use core_proto::{IdentityKeypair, RelayEndpointConfig, RELAY_CONFIG_URI_PREFIX};
use core_transport::TransportMode;
use serde::{Deserialize, Serialize};

use crate::error::HostError;

pub const DEFAULT_IPC_ADDR: &str = "127.0.0.1:19850";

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdentity {
    identity_secret_hex: String,
    room_id: String,
}

/// Persistent host Ed25519 identity + `room_id` stored atomically under `data_dir`.
pub struct HostIdentityStore {
    identity: IdentityKeypair,
    room_id: String,
    path: PathBuf,
}

impl HostIdentityStore {
    pub fn load_or_create(data_dir: &Path) -> Result<Self, HostError> {
        fs::create_dir_all(data_dir)?;
        let path = data_dir.join("host_identity.json");
        if path.exists() {
            let raw = fs::read_to_string(&path)?;
            let parsed: PersistedIdentity = serde_json::from_str(&raw).map_err(|e| {
                HostError::Config(format!(
                    "corrupt host identity file {}: {e}",
                    path.display()
                ))
            })?;
            let bytes = hex::decode(parsed.identity_secret_hex.trim()).map_err(|e| {
                HostError::Config(format!("invalid hex in {}: {e}", path.display()))
            })?;
            if bytes.len() != 32 {
                return Err(HostError::Config(format!(
                    "host identity secret in {} must be 32 bytes",
                    path.display()
                )));
            }
            let mut secret = [0u8; 32];
            secret.copy_from_slice(&bytes);
            let identity = IdentityKeypair::from_secret_bytes(secret);
            let room_id = if parsed.room_id.trim().is_empty() {
                identity.device_id()
            } else {
                parsed.room_id
            };
            return Ok(Self {
                identity,
                room_id,
                path,
            });
        }

        let identity = IdentityKeypair::generate();
        let room_id = identity.device_id();
        let persisted = PersistedIdentity {
            identity_secret_hex: hex::encode(identity.secret_bytes()),
            room_id: room_id.clone(),
        };
        let json_bytes = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| HostError::Config(format!("failed to serialize host identity: {e}")))?;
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

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), HostError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_file_name(format!(
        "{}.tmp.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("identity"),
        std::process::id(),
        rand::random::<u32>()
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        HostError::Io(e)
    })?;
    Ok(())
}

/// Loads a [`RelayEndpointConfig`] from either an `rp-cfg://v1/...` URI or a file containing
/// an `rp-cfg://v1/...` URI, JSON, or `relay.toml`-style key-value pairs.
pub fn load_relay_endpoint(arg: &str) -> Result<RelayEndpointConfig, HostError> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Err(HostError::Config("relay_cfg must not be empty".into()));
    }
    if trimmed.starts_with(RELAY_CONFIG_URI_PREFIX) {
        return RelayEndpointConfig::from_uri(trimmed).map_err(HostError::from);
    }

    let path = Path::new(trimmed);
    let content = fs::read_to_string(path).map_err(|e| {
        HostError::Config(format!(
            "relay_cfg '{}' is neither a valid rp-cfg:// URI nor a readable file: {e}",
            trimmed
        ))
    })?;
    let content_trimmed = content.trim();
    if content_trimmed.starts_with(RELAY_CONFIG_URI_PREFIX) {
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
            "cfg_uri" if val.starts_with(RELAY_CONFIG_URI_PREFIX) => {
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
}

