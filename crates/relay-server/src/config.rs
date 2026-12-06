use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use core_proto::{RelayEndpointConfig, MAX_RELAY_TOKEN_LEN};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

pub const DEFAULT_WSS_PATH: &str = "/v1/connect";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayConfig {
    pub wss_listen: SocketAddr,
    pub quic_listen: SocketAddr,
    pub admin_listen: SocketAddr,
    pub public_host: String,
    #[serde(default = "default_wss_path")]
    pub wss_path: String,
    pub relay_token: String,
    pub admin_secret: String,
    pub cert_path: String,
    pub key_path: String,
    pub tls_sha256_hex: String,
    #[serde(default)]
    pub allow_insecure_local: bool,
    #[serde(default)]
    pub allow_non_loopback_admin: bool,
    #[serde(default = "generate_room_id")]
    pub default_room_id: String,
}

fn default_wss_path() -> String {
    DEFAULT_WSS_PATH.to_string()
}

pub fn generate_hex_token_256() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn generate_room_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn format_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

impl RelayConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read relay config {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML relay config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.relay_token.is_empty() || self.relay_token.len() > MAX_RELAY_TOKEN_LEN {
            anyhow::bail!(
                "relay_token length {} must be in 1..={MAX_RELAY_TOKEN_LEN}",
                self.relay_token.len()
            );
        }
        if self.admin_secret.is_empty() {
            anyhow::bail!("admin_secret must not be empty");
        }
        if self.public_host.trim().is_empty() {
            anyhow::bail!("public_host must not be empty");
        }
        if !self.wss_path.starts_with('/') {
            anyhow::bail!("wss_path '{}' must start with '/'", self.wss_path);
        }
        if !self.allow_non_loopback_admin && !self.admin_listen.ip().is_loopback() {
            anyhow::bail!(
                "admin_listen '{}' must be a loopback address (unless allow_non_loopback_admin is true)",
                self.admin_listen
            );
        }
        let sha_bytes = hex::decode(&self.tls_sha256_hex)
            .context("tls_sha256_hex must be valid hex")?;
        if sha_bytes.len() != 32 {
            anyhow::bail!("tls_sha256_hex must decode to 32 bytes");
        }
        Ok(())
    }

    pub fn resolve_cert_paths(&self, config_path: &Path) -> (PathBuf, PathBuf) {
        let base = config_path.parent().unwrap_or_else(|| Path::new("."));
        let cert = Path::new(&self.cert_path);
        let key = Path::new(&self.key_path);
        let resolved_cert = if cert.is_absolute() {
            cert.to_path_buf()
        } else {
            base.join(cert)
        };
        let resolved_key = if key.is_absolute() {
            key.to_path_buf()
        } else {
            base.join(key)
        };
        (resolved_cert, resolved_key)
    }

    pub fn tls_sha256_bytes(&self) -> Result<[u8; 32]> {
        let decoded = hex::decode(&self.tls_sha256_hex)
            .context("invalid tls_sha256_hex in relay config")?;
        let arr: [u8; 32] = decoded
            .try_into()
            .map_err(|_| anyhow::anyhow!("tls_sha256_hex must be 32 bytes"))?;
        Ok(arr)
    }

    pub fn to_endpoint_config(&self) -> Result<RelayEndpointConfig> {
        let host = format_host_for_url(self.public_host.trim());
        let wss_url = format!("wss://{}:{}{}", host, self.wss_listen.port(), self.wss_path);
        let quic_addr = Some(format!("{}:{}", host, self.quic_listen.port()));
        let cfg = RelayEndpointConfig {
            wss_url,
            quic_addr,
            relay_token: self.relay_token.clone(),
            tls_sha256: Some(self.tls_sha256_bytes()?),
            allow_insecure_local: self.allow_insecure_local,
        };
        cfg.validate().context("invalid generated RelayEndpointConfig")?;
        Ok(cfg)
    }

    pub fn to_cfg_uri(&self) -> Result<String> {
        let endpoint = self.to_endpoint_config()?;
        endpoint.to_uri().context("failed to encode rp-cfg:// URI")
    }

    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create config directory {}", parent.display())
                })?;
            }
        }
        let body = toml::to_string_pretty(self).context("failed to serialize relay config")?;
        write_file_atomic(path, body.as_bytes(), true)
    }
}

pub fn write_file_atomic(path: &Path, bytes: &[u8], restrict_perms: bool) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("relay.tmp");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, bytes)
        .with_context(|| format!("failed to write temporary file {}", tmp_path.display()))?;
    #[cfg(unix)]
    if restrict_perms {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = restrict_perms;
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}
