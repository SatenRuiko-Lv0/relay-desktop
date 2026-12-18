use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;

use core_proto::{IdentityKeypair, PairingBundle, RelayEndpointConfig, VPS_KEY_AUTO_PAIR_CODE};
use core_transport::{TransportConnector, WssTextChannel};

use crate::config::{ClientCredential, CredentialStore, SessionConfig};
use crate::error::ClientError;
use crate::pairing::pair_with_bundle;

/// WebSocket path exposed on the relay server's TLS WSS listener for host presence discovery.
pub const VPS_DIRECTORY_PATH: &str = "/v1/directory";

const DIRECTORY_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const DIRECTORY_IO_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECTORY_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const DIRECTORY_RECONNECT_DELAY: Duration = Duration::from_secs(2);
const DIRECTORY_AUTH_RETRY_DELAY: Duration = Duration::from_secs(5);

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
}

/// Live presence snapshot published by a Windows host to the VPS directory.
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
struct AnnounceAckResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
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
                "directory closed without geo policy response".into(),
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
    let mut ch = WssTextChannel::connect(endpoint, VPS_DIRECTORY_PATH, timeout).await?;
    let req = json!({
        "relay_token": endpoint.relay_token,
        "action": "list_hosts",
    })
    .to_string();
    ch.send_text(req).await?;

    let raw = tokio::time::timeout(timeout, ch.recv_text())
        .await
        .map_err(|_| ClientError::HandshakeTimeout)??
        .ok_or_else(|| ClientError::Transport("directory closed without response".into()))?;
    ch.close().await;

    let resp: ListHostsResponse = serde_json::from_str(&raw)
        .map_err(|e| ClientError::Transport(format!("invalid directory response: {e}")))?;
    if !resp.ok {
        let msg = resp.error.unwrap_or_else(|| "directory request rejected".into());
        if msg.contains("relay_token") {
            return Err(ClientError::RelayAuthRejected(msg));
        }
        return Err(ClientError::Transport(msg));
    }

    let mut out = Vec::with_capacity(resp.hosts.len());
    for h in resp.hosts {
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
        });
    }
    Ok(out)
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
    })
    .to_string()
}

/// Long-running Host task that announces this machine to the personal VPS `/v1/directory`,
/// streams live status changes (display size, active client), enforces bounded send/ack
/// liveness timeouts (reconnecting before relay's 70s eviction), and auto-reconnects on drops.
pub async fn run_host_directory_announcer(
    endpoint: RelayEndpointConfig,
    status_rx: watch::Receiver<HostAnnounceStatus>,
    shutdown_rx: watch::Receiver<bool>,
) {
    run_host_directory_announcer_with_timeouts(
        endpoint,
        status_rx,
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
    mut status_rx: watch::Receiver<HostAnnounceStatus>,
    mut shutdown_rx: watch::Receiver<bool>,
    connect_timeout: Duration,
    io_timeout: Duration,
    keepalive_interval: Duration,
    reconnect_delay: Duration,
) {
    loop {
        if *shutdown_rx.borrow() {
            return;
        }

        let conn_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            r = WssTextChannel::connect(&endpoint, VPS_DIRECTORY_PATH, connect_timeout) => r,
        };

        let mut ch = match conn_res {
            Ok(c) => c,
            Err(err) => {
                tracing::debug!(error = %err, "vps directory connect failed; retrying");
                if sleep_or_shutdown(reconnect_delay, &mut shutdown_rx).await {
                    return;
                }
                continue;
            }
        };

        let init_payload = {
            let st = status_rx.borrow_and_update();
            build_announce_json(&endpoint.relay_token, &st)
        };
        if !matches!(
            tokio::time::timeout(io_timeout, ch.send_text(init_payload)).await,
            Ok(Ok(()))
        ) {
            ch.close().await;
            if sleep_or_shutdown(reconnect_delay, &mut shutdown_rx).await {
                return;
            }
            continue;
        }

        let ack_raw = tokio::time::timeout(io_timeout, ch.recv_text()).await;
        match ack_raw {
            Ok(Ok(Some(txt))) => {
                if let Ok(ack) = serde_json::from_str::<AnnounceAckResponse>(&txt) {
                    if !ack.ok {
                        let msg = ack.error.unwrap_or_default();
                        tracing::warn!(error = %msg, "vps directory announce rejected");
                        ch.close().await;
                        let delay = if msg.contains("relay_token") {
                            DIRECTORY_AUTH_RETRY_DELAY.min(reconnect_delay.max(Duration::from_millis(100)) * 3)
                        } else {
                            reconnect_delay
                        };
                        if sleep_or_shutdown(delay, &mut shutdown_rx).await {
                            return;
                        }
                        continue;
                    }
                }
            }
            _ => {
                ch.close().await;
                if sleep_or_shutdown(reconnect_delay, &mut shutdown_rx).await {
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
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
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
                            awaiting_ack_deadline = None;
                            if let Ok(ack) = serde_json::from_str::<AnnounceAckResponse>(&txt) {
                                if !ack.ok {
                                    tracing::warn!(error = ?ack.error, "vps directory update rejected; reconnecting");
                                    break;
                                }
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }

        ch.close().await;
        if sleep_or_shutdown(reconnect_delay, &mut shutdown_rx).await {
            return;
        }
    }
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
