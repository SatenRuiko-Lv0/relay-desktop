use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rand::Rng;

use core_client::{
    current_unix_sec, decode_pre_auth_control, pair_from_bundle_uri, validate_endpoint_config,
    ClientCredential, ClientError, CredentialStore, SessionConfig,
};
use core_proto::{
    encode_cleartext, validate_pairing_code, Channel, ClientPairingHandshake, Frame, FramePayload,
    PairingBundle, RelayEndpointConfig, RelayStatus, Role,
};
use core_transport::{
    normalize_and_validate_ws_url, Transport, TransportConnectConfig, TransportConnector,
    TransportMessage,
};

use crate::error::FfiError;
use crate::types::{FfiPairingBundle, FfiRelayConfig, FfiTransportMode};

const MAX_URI_LEN: usize = 64 * 1024;
const MAX_ROOM_ID_LEN: usize = 64;
const MAX_DEVICE_NAME_LEN: usize = 128;

fn is_valid_host_str(host: &str) -> bool {
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().is_ok();
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    !host.starts_with('.')
        && !host.ends_with('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn validate_relay_endpoint_uri(
    cfg: &RelayEndpointConfig,
    allow_empty_token: bool,
) -> Result<(), FfiError> {
    if cfg.is_noise_udp() {
        cfg.validate().map_err(|e| FfiError::InvalidUri {
            reason: e.to_string(),
        })?;
        let addr = cfg.udp_addr().ok_or_else(|| FfiError::InvalidUri {
            reason: "Noise-UDP endpoint must include a host:port address".into(),
        })?;
        if addr.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(FfiError::InvalidUri {
                reason: "udp address must not contain whitespace or control characters".into(),
            });
        }
        if let Ok(sock) = addr.parse::<SocketAddr>() {
            if sock.port() == 0 {
                return Err(FfiError::InvalidUri {
                    reason: "udp port must be in 1..=65535".into(),
                });
            }
        } else {
            let Some((qhost, port_str)) = addr.rsplit_once(':') else {
                return Err(FfiError::InvalidUri {
                    reason: format!("invalid udp addr '{addr}'"),
                });
            };
            let port: u16 = port_str.parse().map_err(|_| FfiError::InvalidUri {
                reason: format!("invalid udp port in '{addr}'"),
            })?;
            if port == 0 {
                return Err(FfiError::InvalidUri {
                    reason: "udp port must be in 1..=65535".into(),
                });
            }
            if !is_valid_host_str(qhost) {
                return Err(FfiError::InvalidUri {
                    reason: format!("invalid udp host in '{addr}'"),
                });
            }
        }
        if !allow_empty_token && cfg.relay_token.trim().is_empty() {
            return Err(FfiError::InvalidUri {
                reason: "relay_token must not be empty".into(),
            });
        }
        return Ok(());
    }

    if cfg
        .wss_url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(FfiError::InvalidUri {
            reason: "wss_url must not contain whitespace or control characters".into(),
        });
    }

    if let Some((_, after_scheme)) = cfg.wss_url.split_once("://") {
        if after_scheme.starts_with('/') || after_scheme.starts_with('\\') {
            return Err(FfiError::InvalidUri {
                reason: "wss_url must include a non-empty host authority".into(),
            });
        }
    }

    let (url, host) = normalize_and_validate_ws_url(cfg).map_err(|e| FfiError::InvalidUri {
        reason: e.to_string(),
    })?;
    if !is_valid_host_str(&host) {
        return Err(FfiError::InvalidUri {
            reason: format!("invalid wss_url host '{host}'"),
        });
    }
    if url.port() == Some(0) {
        return Err(FfiError::InvalidUri {
            reason: "wss_url port must be in 1..=65535".into(),
        });
    }

    if let Some(addr) = &cfg.quic_addr {
        if addr.is_empty() || addr.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(FfiError::InvalidUri {
                reason: "quic_addr must not contain whitespace or control characters".into(),
            });
        }
        if let Ok(sock) = addr.parse::<SocketAddr>() {
            if sock.port() == 0 {
                return Err(FfiError::InvalidUri {
                    reason: "quic_addr port must be in 1..=65535".into(),
                });
            }
        } else {
            let Some((qhost, port_str)) = addr.rsplit_once(':') else {
                return Err(FfiError::InvalidUri {
                    reason: format!("invalid quic_addr '{addr}'"),
                });
            };
            let port: u16 = port_str.parse().map_err(|_| FfiError::InvalidUri {
                reason: format!("invalid quic_addr port in '{addr}'"),
            })?;
            if port == 0 {
                return Err(FfiError::InvalidUri {
                    reason: "quic_addr port must be in 1..=65535".into(),
                });
            }
            if !is_valid_host_str(qhost) {
                return Err(FfiError::InvalidUri {
                    reason: format!("invalid quic_addr host in '{addr}'"),
                });
            }
        }
    }

    if !allow_empty_token && cfg.relay_token.trim().is_empty() {
        return Err(FfiError::InvalidUri {
            reason: "relay_token must not be empty".into(),
        });
    }

    Ok(())
}

fn map_validation_err_to_input(err: FfiError) -> FfiError {
    match err {
        FfiError::InvalidUri { reason } | FfiError::Protocol { reason } => {
            FfiError::InvalidInput { reason }
        }
        other => other,
    }
}

/// Strictly validates a direct [`FfiRelayConfig`] input (URL scheme, non-empty authority,
/// whitespace/control characters, valid host, port `!= 0`, `quic_addr`, `tls_sha256`, and
/// `relay_token`), mapping URI and protocol validation failures to [`FfiError::InvalidInput`].
pub(crate) fn validate_ffi_relay_config(
    relay_config: FfiRelayConfig,
    allow_empty_token_for_test: bool,
) -> Result<RelayEndpointConfig, FfiError> {
    let endpoint =
        RelayEndpointConfig::try_from(relay_config).map_err(map_validation_err_to_input)?;
    validate_relay_endpoint_uri(&endpoint, allow_empty_token_for_test)
        .map_err(map_validation_err_to_input)?;
    validate_endpoint_config(&endpoint, allow_empty_token_for_test)?;
    Ok(endpoint)
}

/// Parses and validates an `rp-cfg://v1/...` relay configuration URI without panicking.
#[uniffi::export]
pub fn parse_relay_config(uri: String) -> Result<FfiRelayConfig, FfiError> {
    if uri.len() > MAX_URI_LEN {
        return Err(FfiError::InvalidUri {
            reason: format!("config URI length {} exceeds maximum {MAX_URI_LEN}", uri.len()),
        });
    }
    let cfg = RelayEndpointConfig::from_uri(&uri).map_err(|e| FfiError::InvalidUri {
        reason: e.to_string(),
    })?;
    validate_relay_endpoint_uri(&cfg, cfg.allow_insecure_local)?;
    Ok(cfg.into())
}

/// Parses and validates an `rp-pair://v1/...` first-time pairing bundle URI without panicking.
#[uniffi::export]
pub fn parse_pairing_bundle(uri: String) -> Result<FfiPairingBundle, FfiError> {
    if uri.len() > MAX_URI_LEN {
        return Err(FfiError::InvalidUri {
            reason: format!("pairing URI length {} exceeds maximum {MAX_URI_LEN}", uri.len()),
        });
    }
    let bundle = PairingBundle::from_uri(&uri).map_err(|e| FfiError::InvalidUri {
        reason: e.to_string(),
    })?;
    if bundle.room_id.trim().is_empty() {
        return Err(FfiError::InvalidUri {
            reason: "bundle room_id must not be empty".into(),
        });
    }
    validate_relay_endpoint_uri(&bundle.relay_config, bundle.relay_config.allow_insecure_local)?;
    Ok(bundle.into())
}

/// Converts a raw integer transport mode (`0 = Auto`, `1 = ForceWss`, `2 = ForceQuic`, `3 = TcpRelay`, `4 = NoiseUdp`) safely.
#[uniffi::export]
pub fn parse_transport_mode(raw: i32) -> Result<FfiTransportMode, FfiError> {
    match raw {
        0 => Ok(FfiTransportMode::Auto),
        1 => Ok(FfiTransportMode::ForceWss),
        2 => Ok(FfiTransportMode::ForceQuic),
        3 => Ok(FfiTransportMode::TcpRelay),
        4 => Ok(FfiTransportMode::NoiseUdp),
        other => Err(FfiError::InvalidTransportMode { value: other }),
    }
}

pub fn validate_device_name(device_name: &str) -> Result<(), FfiError> {
    if device_name.trim().is_empty() || device_name.len() > MAX_DEVICE_NAME_LEN {
        return Err(FfiError::InvalidInput {
            reason: format!(
                "device_name must not be empty and length {} must be in 1..={MAX_DEVICE_NAME_LEN}",
                device_name.len()
            ),
        });
    }
    Ok(())
}

pub async fn execute_pair_with_bundle(
    bundle_uri: &str,
    device_name: &str,
    connector: Arc<dyn TransportConnector>,
    store: &dyn CredentialStore,
    config: &SessionConfig,
) -> Result<ClientCredential, FfiError> {
    if bundle_uri.len() > MAX_URI_LEN {
        return Err(FfiError::InvalidUri {
            reason: format!(
                "pairing URI length {} exceeds maximum {MAX_URI_LEN}",
                bundle_uri.len()
            ),
        });
    }
    validate_device_name(device_name)?;
    let bundle = PairingBundle::from_uri(bundle_uri).map_err(|e| FfiError::InvalidUri {
        reason: e.to_string(),
    })?;
    if bundle.room_id.trim().is_empty() {
        return Err(FfiError::InvalidUri {
            reason: "bundle room_id must not be empty".into(),
        });
    }
    validate_relay_endpoint_uri(
        &bundle.relay_config,
        config.allow_empty_token_for_test || bundle.relay_config.allow_insecure_local,
    )?;
    let identity = store.load_or_create_identity()?;
    let cred = pair_from_bundle_uri(
        bundle_uri,
        &identity,
        device_name,
        connector,
        store,
        config,
    )
    .await?;
    Ok(cred)
}

const MAX_PAIR_ATTEMPTS: usize = 3;
const PAIR_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const MIN_PAIR_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

fn is_transient_ffi_pairing_error(err: &FfiError) -> bool {
    matches!(
        err,
        FfiError::PeerDisconnected { .. }
            | FfiError::Timeout { .. }
            | FfiError::Transport { .. }
            | FfiError::NotConnected
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_pair_with_code(
    relay_config: FfiRelayConfig,
    room_id: String,
    pairing_code: String,
    host_id_pub: Option<Vec<u8>>,
    device_name: String,
    connector: Arc<dyn TransportConnector>,
    store: &dyn CredentialStore,
    config: &SessionConfig,
) -> Result<ClientCredential, FfiError> {
    if room_id.trim().is_empty() || room_id.len() > MAX_ROOM_ID_LEN {
        return Err(FfiError::InvalidInput {
            reason: format!(
                "room_id must not be empty and length {} must be in 1..={MAX_ROOM_ID_LEN}",
                room_id.len()
            ),
        });
    }
    validate_device_name(&device_name)?;
    validate_pairing_code(&pairing_code)?;

    let pinned_host_pub = match host_id_pub {
        Some(bytes) => {
            if bytes.len() != 32 {
                return Err(FfiError::InvalidInput {
                    reason: format!("host_id_pub must be 32 bytes, got {}", bytes.len()),
                });
            }
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            Some(arr)
        }
        None => None,
    };

    let endpoint = validate_ffi_relay_config(relay_config, config.allow_empty_token_for_test)?;

    let identity = store.load_or_create_identity()?;
    let pair_timeout = config.handshake_timeout.max(MIN_PAIR_HANDSHAKE_TIMEOUT);
    let mut last_err: Option<FfiError> = None;

    for attempt in 0..MAX_PAIR_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(PAIR_RETRY_BACKOFF).await;
        }
        let conn_id: u64 = rand::thread_rng().gen_range(1..=u64::MAX);
        let mut tcfg =
            TransportConnectConfig::new(Role::Client, room_id.clone(), conn_id, endpoint.clone());
        tcfg.mode = if endpoint.is_noise_udp() {
            if config.transport_mode == core_transport::TransportMode::NoiseUdp {
                core_transport::TransportMode::NoiseUdp
            } else {
                core_transport::TransportMode::Auto
            }
        } else {
            config.transport_mode
        };
        tcfg.lan_listen_addr = config.lan_listen_addr;
        tcfg.lan_include_loopback = config.lan_include_loopback;
        tcfg.lan_direct_tls_sha256 = config.lan_direct_tls_sha256;
        tcfg.lan_direct_server_name = config.lan_direct_server_name.clone();
        tcfg.lan_probe_timeout_ms = config.lan_probe_timeout_ms;
        tcfg.lan_rtt_threshold_ms = config.lan_rtt_threshold_ms;
        tcfg.lan_allow_private_self_signed = config.lan_allow_private_self_signed;
        tcfg.lan_upgrade_control = config.lan_upgrade_control;

        let transport = match connector.connect_control(tcfg).await {
            Ok(t) => t,
            Err(e) => {
                let err = FfiError::from(e);
                if is_transient_ffi_pairing_error(&err) && attempt + 1 < MAX_PAIR_ATTEMPTS {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        };

        let res = run_code_pairing_over_transport(
            transport.as_ref(),
            &identity,
            room_id.clone(),
            device_name.clone(),
            &pairing_code,
            pinned_host_pub,
            endpoint.clone(),
            store,
            pair_timeout,
        )
        .await;
        let _ = transport.close().await;

        match res {
            Ok(cred) => return Ok(cred),
            Err(err) => {
                if is_transient_ffi_pairing_error(&err) && attempt + 1 < MAX_PAIR_ATTEMPTS {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| FfiError::Timeout {
        reason: "timed out waiting for PAIR_RESPONSE".into(),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn run_code_pairing_over_transport(
    transport: &dyn Transport,
    identity: &core_proto::IdentityKeypair,
    room_id: String,
    device_name: String,
    pairing_code: &str,
    pinned_host_pub: Option<[u8; 32]>,
    endpoint: RelayEndpointConfig,
    store: &dyn CredentialStore,
    timeout: Duration,
) -> Result<ClientCredential, FfiError> {
    if transport.initial_control_status() == RelayStatus::RegisteredWaiting {
        wait_for_peer_paired(transport, timeout).await?;
    }

    let (hs, req) = ClientPairingHandshake::start(
        identity,
        room_id.clone(),
        device_name,
        pairing_code,
        pinned_host_pub,
    )
    .map_err(|e| FfiError::PairingFailed {
        reason: e.to_string(),
    })?;

    let req_frame = Frame::new(1, 0, FramePayload::PairRequest(req))?;
    let wire = encode_cleartext(&req_frame)?;
    tokio::time::timeout(timeout, transport.send(Channel::Control, &wire))
        .await
        .map_err(|_| FfiError::Timeout {
            reason: "timed out sending PAIR_REQUEST".into(),
        })??;

    let resp_frame = tokio::time::timeout(timeout, async {
        loop {
            match transport.recv(Channel::Control).await? {
                TransportMessage::WireRecord(bytes) => {
                    return decode_pre_auth_control(&bytes).map_err(FfiError::from);
                }
                TransportMessage::RelayNotice(reply) => match reply.status {
                    RelayStatus::RegisteredWaiting
                    | RelayStatus::PeerPaired
                    | RelayStatus::MediaBound => continue,
                    RelayStatus::AuthRejected => {
                        return Err(FfiError::RelayAuthRejected {
                            reason: reply.reason,
                        });
                    }
                    RelayStatus::PeerDisconnected => {
                        return Err(FfiError::PeerDisconnected {
                            reason: reply.reason,
                        });
                    }
                    RelayStatus::ReplacedByNewSession => {
                        return Err(FfiError::ReplacedByNewSession);
                    }
                },
            }
        }
    })
    .await
    .map_err(|_| FfiError::Timeout {
        reason: "timed out waiting for PAIR_RESPONSE".into(),
    })??;

    let FramePayload::PairResponse(resp) = resp_frame.payload else {
        return Err(FfiError::PairingFailed {
            reason: format!(
                "expected PAIR_RESPONSE, got {:?}",
                resp_frame.header.frame_type
            ),
        });
    };

    let host_id_pub = resp.host_id_pub;
    let trust_secret = hs.finish(&resp).map_err(|e| FfiError::PairingFailed {
        reason: e.to_string(),
    })?;

    let cred = ClientCredential {
        room_id,
        host_id_pub,
        trust_secret,
        relay_config: endpoint,
        paired_at_sec: current_unix_sec(),
    };
    store.save_identity(identity)?;
    store.save_credential(&cred)?;
    Ok(cred)
}

async fn wait_for_peer_paired(transport: &dyn Transport, timeout: Duration) -> Result<(), FfiError> {
    tokio::time::timeout(timeout, async {
        loop {
            match transport.recv(Channel::Control).await? {
                TransportMessage::RelayNotice(reply) => match reply.status {
                    RelayStatus::PeerPaired => return Ok(()),
                    RelayStatus::RegisteredWaiting | RelayStatus::MediaBound => continue,
                    RelayStatus::AuthRejected => {
                        return Err(ClientError::RelayAuthRejected(reply.reason).into());
                    }
                    RelayStatus::PeerDisconnected => {
                        return Err(ClientError::PeerDisconnected(reply.reason).into());
                    }
                    RelayStatus::ReplacedByNewSession => {
                        return Err(ClientError::ReplacedByNewSession.into());
                    }
                },
                TransportMessage::WireRecord(_) => {
                    return Err(FfiError::Transport {
                        reason: "received wire record before PeerPaired".into(),
                    });
                }
            }
        }
    })
    .await
    .map_err(|_| FfiError::Timeout {
        reason: "timed out waiting for peer on relay".into(),
    })?
}
