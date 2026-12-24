use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use core_proto::{
    derive_psk_bytes, generate_noise_static_keypair, RelayAccessKey, RelayEndpointConfig,
    MAX_RELAY_TOKEN_LEN,
};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::geo::{parse_cidr_list, GeoPolicyMode};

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
    #[serde(default)]
    pub geo_policy: GeoPolicyMode,
    #[serde(default)]
    pub geo_allow_cidrs: Vec<String>,
    #[serde(default)]
    pub cn_cidr_path: Option<String>,
    /// When `true`, `relay-server` runs strictly as a single-port zero-certificate `Noise-IKpsk2`
    /// true 0-RTT UDP relay (`quic_listen` only; `wss_listen` TCP port and TLS certs are unused).
    #[serde(default)]
    pub noise_only: bool,
    #[serde(default)]
    pub noise_priv_hex: Option<String>,
    #[serde(default)]
    pub noise_pub_hex: Option<String>,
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
        if !self.noise_only {
            let sha_bytes = hex::decode(&self.tls_sha256_hex)
                .context("tls_sha256_hex must be valid hex")?;
            if sha_bytes.len() != 32 {
                anyhow::bail!("tls_sha256_hex must decode to 32 bytes");
            }
        }
        if self.noise_only {
            if let Some(ref p) = self.noise_priv_hex {
                let raw = hex::decode(p.trim()).context("noise_priv_hex must be valid hex")?;
                if raw.len() != 32 {
                    anyhow::bail!("noise_priv_hex must decode to 32 bytes");
                }
            }
            if let Some(ref p) = self.noise_pub_hex {
                let raw = hex::decode(p.trim()).context("noise_pub_hex must be valid hex")?;
                if raw.len() != 32 {
                    anyhow::bail!("noise_pub_hex must decode to 32 bytes");
                }
            }
        }
        parse_cidr_list(&self.geo_allow_cidrs).context("invalid geo_allow_cidrs entry")?;
        if let Some(ref cidr_path) = self.cn_cidr_path {
            if cidr_path.trim().is_empty() {
                anyhow::bail!("cn_cidr_path must not be empty when set");
            }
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

    /// Generates an X25519 static keypair if not already present. Returns `true` if generated.
    pub fn ensure_noise_keys(&mut self) -> Result<bool> {
        if self.noise_priv_hex.is_some() && self.noise_pub_hex.is_some() {
            return Ok(false);
        }
        let (priv_b, pub_b) = generate_noise_static_keypair();
        self.noise_priv_hex = Some(hex::encode(priv_b));
        self.noise_pub_hex = Some(hex::encode(pub_b));
        Ok(true)
    }

    pub fn noise_keypair(&self) -> Result<([u8; 32], [u8; 32])> {
        let priv_hex = self
            .noise_priv_hex
            .as_deref()
            .context("missing noise_priv_hex in relay config")?;
        let pub_hex = self
            .noise_pub_hex
            .as_deref()
            .context("missing noise_pub_hex in relay config")?;
        let priv_vec = hex::decode(priv_hex.trim()).context("invalid noise_priv_hex")?;
        let pub_vec = hex::decode(pub_hex.trim()).context("invalid noise_pub_hex")?;
        let priv_b: [u8; 32] = priv_vec
            .try_into()
            .map_err(|_| anyhow::anyhow!("noise_priv_hex must be 32 bytes"))?;
        let pub_b: [u8; 32] = pub_vec
            .try_into()
            .map_err(|_| anyhow::anyhow!("noise_pub_hex must be 32 bytes"))?;
        Ok((priv_b, pub_b))
    }

    pub fn to_key_uri(&self) -> Result<String> {
        let (_priv_b, pub_b) = self.noise_keypair()?;
        let psk = derive_psk_bytes(&self.relay_token);
        Ok(RelayAccessKey {
            server_noise_pub: pub_b,
            psk,
        }
        .to_key_uri())
    }

    pub fn to_endpoint_config(&self) -> Result<RelayEndpointConfig> {
        let host = format_host_for_url(self.public_host.trim());
        if self.noise_only || self.noise_pub_hex.is_some() {
            let (_priv_b, pub_b) = self.noise_keypair()?;
            let addr = format!("{host}:{}", self.quic_listen.port());
            let psk_hex = hex::encode(derive_psk_bytes(&self.relay_token));
            let cfg = RelayEndpointConfig {
                wss_url: format!("udp://{addr}"),
                quic_addr: Some(addr),
                relay_token: psk_hex,
                tls_sha256: None,
                allow_insecure_local: false,
                noise_pub: Some(pub_b),
            };
            cfg.validate()
                .context("invalid generated Noise-UDP RelayEndpointConfig")?;
            return Ok(cfg);
        }
        let wss_url = format!("wss://{}:{}{}", host, self.wss_listen.port(), self.wss_path);
        let quic_addr = Some(format!("{}:{}", host, self.quic_listen.port()));
        let cfg = RelayEndpointConfig {
            wss_url,
            quic_addr,
            relay_token: self.relay_token.clone(),
            tls_sha256: Some(self.tls_sha256_bytes()?),
            allow_insecure_local: self.allow_insecure_local,
            noise_pub: None,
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
    if !parent.as_os_str().is_empty() && !parent.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            if restrict_perms {
                builder.mode(0o700);
            }
            builder.create(parent).with_context(|| {
                format!("failed to create directory {}", parent.display())
            })?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create directory {}", parent.display())
            })?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("relay.tmp");

    let mut tmp_path = None;
    let mut tmp_file = None;
    for _ in 0..8 {
        let mut rnd = [0u8; 8];
        OsRng.fill_bytes(&mut rnd);
        let candidate = parent.join(format!(".{file_name}.tmp.{}", hex::encode(rnd)));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(if restrict_perms { 0o600 } else { 0o644 });
        }
        match opts.open(&candidate) {
            Ok(f) => {
                tmp_path = Some(candidate);
                tmp_file = Some(f);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create temporary file {}", candidate.display())
                });
            }
        }
    }
    let tmp_path = tmp_path.context("failed to allocate unique temporary filename")?;
    let mut file = tmp_file.context("failed to open temporary file")?;

    let write_res: Result<()> = (|| {
        #[cfg(unix)]
        if restrict_perms {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!(
                        "failed to enforce 0600 permissions on {}",
                        tmp_path.display()
                    )
                })?;
        }
        #[cfg(not(unix))]
        let _ = restrict_perms;
        file.write_all(bytes)
            .with_context(|| format!("failed to write temporary file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync temporary file {}", tmp_path.display()))?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                tmp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}
