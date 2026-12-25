use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use core_client::{
    fetch_relay_geo_policy, set_relay_geo_policy, validate_endpoint_config, GeoPolicyMode,
    HostAnnounceStatus, HostHandle, RelayGeoPolicyStatus, TrustStoreRepository,
};
use core_proto::{DisplayConfig, MonitorInfo, MonitorList, RelayEndpointConfig};
use core_transport::DirectPathKind;
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Notify, Semaphore};
use tracing::{debug, warn};

use crate::autostart::{self, AutostartStatus};
use crate::capture::{enumerate_monitors, monitor_device_name, CaptureBounds};
use crate::config::{generate_ipc_token, HostSettings, SharedDeviceAuditStore};
use crate::control::{is_process_elevated, ControlDispatcher, InputRecord};
use crate::display::{DisplayManager, DisplayState};
use crate::error::HostError;
use crate::flow::HostFlowBridge;
use crate::system_ops::{self, ServiceStatus};

const MAX_HTTP_REQ_BYTES: usize = 128 * 1024;
const MAX_IPC_CONNS: usize = 64;
const MAX_WS_TICKETS: usize = 64;
const WS_TICKET_TTL: Duration = Duration::from_secs(30);
const WS_MAX_MESSAGE_BYTES: usize = 128 * 1024;
const WS_MAX_FRAME_BYTES: usize = 128 * 1024;
const WS_MAX_WRITE_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const RELAY_GEO_POLICY_TIMEOUT: Duration = Duration::from_secs(6);
const IPC_CSP_HEADER: &str = "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:* ws://localhost:* ws://[::1]:*; frame-ancestors 'none'; object-src 'none'; base-uri 'none'";
/// Maximum allowed pairing code TTL via `/host/pairing/create` (`SEC-03`: 24h cap).
pub const MAX_PAIRING_TTL_MS: u64 = 86_400_000;
pub const IPC_TOKEN_HEADER: &str = "X-Relay-Token";

/// Live capture target parameters broadcast from session/IPC control to capture & encode threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureTarget {
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub monitor_index: u32,
    pub scale_to_target: bool,
}

/// Shared host state exposed to the localhost HTTP/IPC server, desktop GUI app, and WebUI.
pub struct HostIpcState {
    pub room_id: String,
    pub data_dir: PathBuf,
    pub ipc_token: String,
    pub allow_empty_token_for_test: bool,
    pub host_name: RwLock<String>,
    pub allow_vps_key_connect: AtomicBool,
    pub lan_probe: AtomicBool,
    pub lan_listener_bound: bool,
    pub relay_cfg_uri: Option<String>,
    pub relay_config_error: Option<String>,
    pub fec_mode: RwLock<core_proto::FecMode>,
    pub relay_transport_mode: RwLock<String>,
    pub device_audit: Arc<SharedDeviceAuditStore>,
    pub announce_status_tx: watch::Sender<HostAnnounceStatus>,
    pub restart_notify: Arc<Notify>,
    pub exit_notify: Arc<Notify>,
    pub show_notify: Arc<Notify>,
    pub monitor_list_notify: Arc<Notify>,
    pub ui_shell_alive: AtomicBool,
    pub active_sessions: AtomicUsize,
    pub tray_pid: Mutex<Option<u32>>,
    pub trust_repo: Arc<dyn TrustStoreRepository>,
    pub host_handle: Option<HostHandle>,
    pub relay_config: Option<RelayEndpointConfig>,
    pub display_mgr: Arc<dyn DisplayManager>,
    pub dispatcher: Arc<ControlDispatcher>,
    pub flow: Arc<Mutex<HostFlowBridge>>,
    pub capture_reconfigure_tx: watch::Sender<CaptureTarget>,
    pub mock_capture: bool,
    pub mock_monitors: Vec<MonitorInfo>,
    pub active_monitor_index: AtomicU32,
    pub clear_media_queues: Arc<dyn Fn() + Send + Sync>,
    pub media_epoch: Arc<AtomicU64>,
    pub need_video_config_flag: Arc<AtomicBool>,
    pub force_idr_flag: Arc<AtomicBool>,
    pub static_capture: Arc<AtomicBool>,
    pub encoded_frames: Arc<AtomicU64>,
    pub skipped_frames: Arc<AtomicU64>,
}

#[derive(Debug, Deserialize)]
struct CreatePairingReq {
    #[serde(default)]
    ttl_s: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct DeviceIdReq {
    device_id: String,
}

#[derive(Debug, Deserialize)]
struct RegisterUiReq {
    #[allow(dead_code)]
    #[serde(default)]
    pid: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct UpdateCaptureReq {
    static_mode: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateDisplayReq {
    #[serde(default)]
    target_width: Option<u16>,
    #[serde(default)]
    target_height: Option<u16>,
    #[serde(default)]
    fps: Option<u8>,
    #[serde(default)]
    privacy_screen: Option<bool>,
    #[serde(default)]
    virtual_display: Option<bool>,
    #[serde(default)]
    monitor_index: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct UpdateConfigReq {
    #[serde(default)]
    relay_cfg_uri: Option<String>,
    #[serde(default)]
    relay_addr: Option<String>,
    #[serde(default)]
    relay_key_uri: Option<String>,
    #[serde(default)]
    fec_mode: Option<core_proto::FecMode>,
    #[serde(default)]
    relay_transport_mode: Option<String>,
    #[serde(default)]
    host_name: Option<String>,
    #[serde(default)]
    fps: Option<u8>,
    #[serde(default)]
    allow_vps_key_connect: Option<bool>,
    #[serde(default)]
    lan_probe: Option<bool>,
    #[allow(dead_code)]
    #[serde(default)]
    transport_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SetGeoPolicyReq {
    mode: String,
}

fn parse_geo_policy_mode_req(body: &[u8]) -> Result<GeoPolicyMode, String> {
    let parsed: SetGeoPolicyReq =
        serde_json::from_slice(body).map_err(|err| format!("invalid JSON: {err}"))?;
    match parsed.mode.trim() {
        "auto" => Ok(GeoPolicyMode::Auto),
        "block_cn" => Ok(GeoPolicyMode::BlockCn),
        "block_non_cn" => Ok(GeoPolicyMode::BlockNonCn),
        "allow_all" => Ok(GeoPolicyMode::AllowAll),
        other => Err(format!(
            "invalid geo_policy mode '{other}' (expected auto, block_cn, block_non_cn, or allow_all)"
        )),
    }
}

fn geo_policy_status_json(st: &RelayGeoPolicyStatus) -> serde_json::Value {
    json!({
        "ok": true,
        "supported": true,
        "configured": st.configured,
        "effective": st.effective,
        "vps_region": st.vps_region,
        "blocked_count": st.blocked_count,
        "cn_v4_ranges": st.cn_v4_ranges,
        "cn_v6_ranges": st.cn_v6_ranges,
    })
}

fn geo_policy_unconfigured_json() -> serde_json::Value {
    json!({
        "ok": false,
        "supported": false,
        "error": "尚未配置个人 VPS 中继",
    })
}

fn geo_policy_error_json(msg: &str, force_unsupported: bool) -> serde_json::Value {
    let lower = msg.to_ascii_lowercase();
    let unsupported = force_unsupported
        || lower.contains("unknown")
        || lower.contains("unsupported")
        || lower.contains("unrecognized");
    json!({
        "ok": false,
        "supported": !unsupported,
        "error": msg,
    })
}

#[derive(Debug, Deserialize)]
struct UpdateAutostartReq {
    enabled: bool,
    #[serde(default)]
    elevated: bool,
    #[serde(default)]
    minimized: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct ActiveClientJson {
    pub device_id: String,
    pub device_name: String,
}

#[derive(Debug, Serialize)]
pub struct HostStateSnapshot {
    pub room_id: String,
    pub host_name: String,
    pub is_elevated: bool,
    pub autostart: AutostartStatus,
    pub service: ServiceStatus,
    pub blocked_input_count: u64,
    pub relay_configured: bool,
    pub relay_wss_url: Option<String>,
    pub relay_addr: Option<String>,
    pub relay_key_uri: Option<String>,
    pub relay_protocol: &'static str,
    pub relay_transport_mode: String,
    pub fec_mode: core_proto::FecMode,
    pub relay_cfg_uri: Option<String>,
    pub relay_config_error: Option<String>,
    pub allow_vps_key_connect: bool,
    pub lan_probe: bool,
    pub active_transport: Option<String>,
    pub direct_path: Option<String>,
    pub direct_control_active: bool,
    pub active_client: Option<ActiveClientJson>,
    pub ui_shell_alive: bool,
    pub ui_shell_pid: Option<u32>,
    pub active_sessions: usize,
    pub forced_idr_count: u64,
    pub encoded_frames: u64,
    pub skipped_frames: u64,
    pub flow_state: &'static str,
    pub bitrate_kbps: u32,
    pub display_config: DisplayState,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor_index: u32,
    pub quality_config: QualityConfigJson,
    pub clipboard_text: String,
    pub received_inputs: Vec<InputRecord>,
}

#[derive(Debug, Serialize)]
pub struct QualityConfigJson {
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub prefer_codec: u8,
}

impl HostIpcState {
    /// Returns the per-boot 256-bit hex IPC authentication token required on `/host/*` routes.
    pub fn ipc_token(&self) -> &str {
        &self.ipc_token
    }

    /// Returns the live ordered monitor list (using `mock_monitors` in mock mode when configured,
    /// or a single mock monitor reflecting `display_mgr.current()`).
    pub fn current_monitors(&self) -> Vec<MonitorInfo> {
        if self.mock_capture {
            if !self.mock_monitors.is_empty() {
                return self.mock_monitors.clone();
            }
            let cur = self.display_mgr.current();
            return vec![MonitorInfo {
                index: 0,
                name: "显示器 1".to_owned(),
                left: 0,
                top: 0,
                width: cur.target_width.max(2) & !1,
                height: cur.target_height.max(2) & !1,
                is_primary: true,
            }];
        }
        enumerate_monitors()
    }

    /// Returns a validated `MonitorList` snapshot containing all monitors and the active index.
    pub fn current_monitor_list(&self) -> MonitorList {
        let monitors = self.current_monitors();
        let stored = self.active_monitor_index.load(Ordering::Acquire);
        let active_index = if monitors.iter().any(|m| m.index == stored) {
            stored
        } else {
            let fallback = monitors.first().map(|m| m.index).unwrap_or(0);
            self.active_monitor_index.store(fallback, Ordering::Release);
            fallback
        };
        MonitorList {
            monitors,
            active_index,
        }
    }

    /// Hot-switches the actively captured monitor to `monitor_index`:
    /// cancels active touches & held mouse buttons, updates `CaptureBounds` immediately, clears
    /// stale queued frames, bumps `media_epoch` + `need_video_config_flag` + `force_idr_flag`,
    /// reconfigures capture/encode threads, and notifies connected monitor-aware clients.
    pub fn switch_monitor(&self, monitor_index: u32) -> Result<MonitorList, HostError> {
        let monitors = self.current_monitors();
        let Some(target) = monitors.iter().find(|m| m.index == monitor_index).cloned() else {
            return Err(HostError::Display(format!(
                "monitor_index {monitor_index} out of range (available: {})",
                monitors.len()
            )));
        };

        self.dispatcher.reset_session_caches();
        let bounds = CaptureBounds::from_rect(
            target.left,
            target.top,
            target.left.saturating_add(target.width as i32),
            target.top.saturating_add(target.height as i32),
        );
        self.dispatcher.set_capture_bounds(bounds);
        if !self.mock_capture {
            self.display_mgr
                .set_active_monitor_device(monitor_device_name(target.index));
        }
        self.active_monitor_index
            .store(target.index, Ordering::Release);
        (self.clear_media_queues)();

        let cur_fps = self.display_mgr.current().fps.max(1);
        self.flow.lock().unwrap_or_else(|e| e.into_inner()).on_media_reconfigure();
        self.media_epoch.fetch_add(1, Ordering::AcqRel);
        self.need_video_config_flag.store(true, Ordering::Release);
        self.force_idr_flag.store(true, Ordering::Release);
        let _ = self.capture_reconfigure_tx.send(CaptureTarget {
            width: target.width,
            height: target.height,
            fps: cur_fps,
            monitor_index: target.index,
            scale_to_target: false,
        });
        self.announce_status_tx.send_modify(|st| {
            st.width = target.width;
            st.height = target.height;
            st.fps = cur_fps;
        });
        self.monitor_list_notify.notify_one();

        Ok(MonitorList {
            monitors,
            active_index: target.index,
        })
    }

    pub fn snapshot(&self) -> HostStateSnapshot {
        self.snapshot_with_opts(false)
    }

    pub fn snapshot_lite(&self) -> HostStateSnapshot {
        self.snapshot_with_opts(true)
    }

    fn snapshot_with_opts(&self, lite: bool) -> HostStateSnapshot {
        let (forced_idr_count, flow_state, bitrate_kbps, qc) = {
            let flow = self.flow.lock().unwrap_or_else(|e| e.into_inner());
            (
                flow.forced_idr_count(),
                flow.state_label().as_str(),
                flow.target_bitrate_kbps(),
                flow.quality_config(),
            )
        };
        let active_client = self
            .host_handle
            .as_ref()
            .and_then(|h| h.active_client_info())
            .map(|(device_id, device_name)| ActiveClientJson {
                device_id,
                device_name,
            });
        let stats = self.host_handle.as_ref().map(|h| h.stats());
        let active_transport = stats
            .as_ref()
            .and_then(|s| s.active_transport)
            .map(|k| format!("{k:?}"));
        let direct_path = stats
            .as_ref()
            .filter(|s| s.direct_path != DirectPathKind::None)
            .map(|s| format!("{:?}", s.direct_path));
        let direct_control_active = stats.as_ref().is_some_and(|s| s.direct_control_active);
        let mon_list = self.current_monitor_list();
        HostStateSnapshot {
            room_id: self.room_id.clone(),
            host_name: self.host_name.read().unwrap_or_else(|e| e.into_inner()).clone(),
            is_elevated: is_process_elevated(),
            autostart: autostart::cached_status(),
            service: system_ops::cached_service_status(),
            blocked_input_count: self.dispatcher.blocked_input_count(),
            relay_configured: self.relay_config.is_some(),
            relay_wss_url: self.relay_config.as_ref().map(|r| r.wss_url.clone()),
            relay_addr: self.relay_config.as_ref().and_then(|r| r.udp_addr()),
            relay_key_uri: self.relay_config.as_ref().and_then(|r| r.to_key_uri().ok()),
            relay_protocol: match self.relay_config.as_ref() {
                Some(r) if r.is_noise_udp() => "noise_dual_0rtt",
                Some(_) => "legacy_quic",
                None => "none",
            },
            relay_transport_mode: self
                .relay_transport_mode
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            fec_mode: *self.fec_mode.read().unwrap_or_else(|e| e.into_inner()),
            relay_cfg_uri: self.relay_cfg_uri.clone(),
            relay_config_error: self.relay_config_error.clone(),
            allow_vps_key_connect: self.allow_vps_key_connect.load(Ordering::Acquire),
            lan_probe: self.lan_probe.load(Ordering::Acquire),
            active_transport,
            direct_path,
            direct_control_active,
            active_client,
            ui_shell_alive: self.ui_shell_alive.load(Ordering::Acquire),
            ui_shell_pid: *self.tray_pid.lock().unwrap_or_else(|e| e.into_inner()),
            active_sessions: self.active_sessions.load(Ordering::Acquire),
            forced_idr_count,
            encoded_frames: self.encoded_frames.load(Ordering::Acquire),
            skipped_frames: self.skipped_frames.load(Ordering::Acquire),
            flow_state,
            bitrate_kbps,
            display_config: self.display_mgr.current(),
            monitors: mon_list.monitors,
            active_monitor_index: mon_list.active_index,
            quality_config: QualityConfigJson {
                max_bitrate_kbps: qc.max_bitrate_kbps,
                min_bitrate_kbps: qc.min_bitrate_kbps,
                prefer_codec: qc.prefer_codec as u8,
            },
            clipboard_text: if lite {
                String::new()
            } else {
                self.dispatcher.clipboard_text()
            },
            received_inputs: if lite {
                Vec::new()
            } else {
                self.dispatcher.received_inputs()
            },
        }
    }
}

/// Splits a raw HTTP/1.x response into `(status_code, body_slice)` without ever panicking on
/// empty or `< 4`-byte truncated connections (`WIN-02`).
pub fn split_http_response(raw: &[u8]) -> Result<(u16, &[u8]), HostError> {
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(HostError::Ipc(format!(
            "incomplete HTTP response ({} bytes)",
            raw.len()
        )));
    };
    let hdr_end = pos + 4;
    let mut hdrs = [httparse::EMPTY_HEADER; 32];
    let mut resp = httparse::Response::new(&mut hdrs);
    let parsed = resp
        .parse(&raw[..hdr_end])
        .map_err(|e| HostError::Ipc(format!("malformed HTTP response headers: {e}")))?;
    if !parsed.is_complete() {
        return Err(HostError::Ipc("incomplete HTTP response headers".into()));
    }
    let code = resp
        .code
        .ok_or_else(|| HostError::Ipc("missing HTTP status code".into()))?;
    Ok((code, &raw[hdr_end..]))
}

fn validate_loopback_host(host: Option<&str>, port: u16) -> bool {
    let Some(raw) = host else {
        return false;
    };
    let h = raw.trim();
    h.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
        || h.eq_ignore_ascii_case(&format!("[::1]:{port}"))
        || h.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

fn validate_origin_and_fetch_site(
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
    port: u16,
) -> bool {
    if let Some(sfs) = sec_fetch_site {
        if sfs.trim().eq_ignore_ascii_case("cross-site") {
            return false;
        }
    }
    if let Some(raw) = origin {
        let o = raw.trim();
        let allowed = o.eq_ignore_ascii_case(&format!("http://127.0.0.1:{port}"))
            || o.eq_ignore_ascii_case(&format!("http://[::1]:{port}"))
            || o.eq_ignore_ascii_case(&format!("http://localhost:{port}"));
        if !allowed {
            return false;
        }
    }
    true
}

fn validate_json_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn verify_relay_token(provided: Option<&str>, expected: &str) -> bool {
    let Some(p) = provided else {
        return false;
    };
    let pb = p.trim().as_bytes();
    let eb = expected.as_bytes();
    !eb.is_empty() && pb.len() == eb.len() && bool::from(pb.ct_eq(eb))
}

fn parse_relay_endpoint_uri_only(raw: &str) -> Result<RelayEndpointConfig, HostError> {
    let trimmed = raw.trim();
    if trimmed.starts_with(core_proto::RELAY_UDP_URI_PREFIX)
        || trimmed.starts_with(core_proto::RELAY_CONFIG_URI_PREFIX)
    {
        RelayEndpointConfig::from_uri(trimmed).map_err(HostError::from)
    } else if trimmed.starts_with(core_proto::RELAY_KEY_URI_PREFIX) {
        Err(HostError::Config(
            "rp-key://v1/... requires relay_addr (use rp-udp://v1/... or rp-cfg://v1/... for standalone URI)".into(),
        ))
    } else {
        Err(HostError::Config(
            "only rp-udp://v1/, rp-cfg://v1/, or rp-key://v1/ URIs are allowed (local file paths are rejected)".into(),
        ))
    }
}

fn parse_relay_key_and_addr_uri_only(
    key_str: &str,
    addr_trimmed: &str,
) -> Result<RelayEndpointConfig, HostError> {
    let key_trimmed = key_str.trim();
    if key_trimmed.starts_with(core_proto::RELAY_UDP_URI_PREFIX)
        || key_trimmed.starts_with(core_proto::RELAY_CONFIG_URI_PREFIX)
    {
        let base = parse_relay_endpoint_uri_only(key_trimmed)?;
        if addr_trimmed.is_empty() {
            Ok(base)
        } else {
            base.with_addr(addr_trimmed).map_err(Into::into)
        }
    } else if key_trimmed.starts_with(core_proto::RELAY_KEY_URI_PREFIX) {
        RelayEndpointConfig::from_key_and_addr(key_trimmed, addr_trimmed).map_err(Into::into)
    } else {
        Err(HostError::Config(
            "only rp-udp://v1/, rp-cfg://v1/, or rp-key://v1/ URIs are allowed (local file paths are rejected)".into(),
        ))
    }
}

struct WsTicketStore {
    tickets: HashMap<String, Instant>,
    ttl: Duration,
    max_entries: usize,
}

impl WsTicketStore {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            tickets: HashMap::new(),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        self.tickets.retain(|_, exp| *exp > now);
    }

    fn issue(&mut self, now: Instant) -> String {
        self.prune_expired(now);
        while self.tickets.len() >= self.max_entries {
            let Some(oldest_key) = self
                .tickets
                .iter()
                .min_by_key(|(_, exp)| **exp)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.tickets.remove(&oldest_key);
        }
        let ticket = generate_ipc_token();
        self.tickets.insert(ticket.clone(), now + self.ttl);
        ticket
    }

    fn consume(&mut self, candidate: Option<&str>, now: Instant) -> bool {
        self.prune_expired(now);
        let Some(raw) = candidate.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let mut matched_key: Option<String> = None;
        let cand_bytes = raw.as_bytes();
        for key in self.tickets.keys() {
            let kb = key.as_bytes();
            if kb.len() == cand_bytes.len() && bool::from(kb.ct_eq(cand_bytes)) {
                matched_key = Some(key.clone());
            }
        }
        match matched_key {
            Some(k) => self.tickets.remove(&k).is_some_and(|exp| exp > now),
            None => false,
        }
    }
}

struct IpcServerContext {
    config_save_lock: tokio::sync::Mutex<()>,
    ws_tickets: Mutex<WsTicketStore>,
}

impl IpcServerContext {
    fn new() -> Self {
        Self {
            config_save_lock: tokio::sync::Mutex::new(()),
            ws_tickets: Mutex::new(WsTicketStore::new(WS_TICKET_TTL, MAX_WS_TICKETS)),
        }
    }
}

fn build_viewer_ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    cfg.max_message_size = Some(WS_MAX_MESSAGE_BYTES);
    cfg.max_frame_size = Some(WS_MAX_FRAME_BYTES);
    cfg.max_write_buffer_size = WS_MAX_WRITE_BUFFER_BYTES;
    cfg
}

pub async fn run_ipc_server(
    listener: TcpListener,
    state: Arc<HostIpcState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), HostError> {
    let bound_addr = listener.local_addr()?;
    let conn_sem = Arc::new(Semaphore::new(MAX_IPC_CONNS));
    let ctx = Arc::new(IpcServerContext::new());
    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "IPC accept error");
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    debug!(peer = %peer, max_conns = MAX_IPC_CONNS, "IPC connection cap reached; dropping socket");
                    drop(stream);
                    continue;
                };
                let state = Arc::clone(&state);
                let ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(err) = handle_http_conn(stream, bound_addr, state, ctx).await {
                        debug!(peer = %peer, error = %err, "IPC connection error");
                    }
                });
            }
        }
    }
    Ok(())
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    host: Option<String>,
    origin: Option<String>,
    sec_fetch_site: Option<String>,
    content_type: Option<String>,
    relay_token: Option<String>,
    upgrade: Option<String>,
    sec_websocket_key: Option<String>,
    duplicate_security_header: bool,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>, HostError> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let mut header_end = None;

    while header_end.is_none() {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(HostError::Ipc(
                "unexpected EOF while reading HTTP headers".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HTTP_REQ_BYTES {
            return Err(HostError::Ipc("HTTP request too large".into()));
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
        }
    }

    let hdr_end = header_end.unwrap();
    let mut headers_buf = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers_buf);
    let status = req
        .parse(&buf[..hdr_end])
        .map_err(|e| HostError::Ipc(format!("malformed HTTP request: {e}")))?;
    if !status.is_complete() {
        return Err(HostError::Ipc("incomplete HTTP headers".into()));
    }

    let method = req
        .method
        .ok_or_else(|| HostError::Ipc("missing HTTP method".into()))?
        .to_string();
    let raw_path = req
        .path
        .ok_or_else(|| HostError::Ipc("missing HTTP path".into()))?;
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (raw_path.to_string(), None),
    };

    let mut content_length: usize = 0;
    let mut host: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut sec_fetch_site: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut relay_token: Option<String> = None;
    let mut upgrade: Option<String> = None;
    let mut sec_websocket_key: Option<String> = None;
    let mut duplicate_security_header = false;

    for h in req.headers.iter() {
        let val = std::str::from_utf8(h.value)
            .map_err(|_| HostError::Ipc("non-UTF8 HTTP header value".into()))?
            .trim();
        if h.name.eq_ignore_ascii_case("content-length") {
            content_length = val
                .parse()
                .map_err(|_| HostError::Ipc("invalid Content-Length".into()))?;
        } else if h.name.eq_ignore_ascii_case("host") {
            if host.replace(val.to_owned()).is_some() {
                duplicate_security_header = true;
            }
        } else if h.name.eq_ignore_ascii_case("origin") {
            if origin.replace(val.to_owned()).is_some() {
                duplicate_security_header = true;
            }
        } else if h.name.eq_ignore_ascii_case("sec-fetch-site") {
            if sec_fetch_site.replace(val.to_owned()).is_some() {
                duplicate_security_header = true;
            }
        } else if h.name.eq_ignore_ascii_case("content-type") {
            if content_type.replace(val.to_owned()).is_some() {
                duplicate_security_header = true;
            }
        } else if h.name.eq_ignore_ascii_case("upgrade") {
            upgrade = Some(val.to_owned());
        } else if h.name.eq_ignore_ascii_case("sec-websocket-key") {
            sec_websocket_key = Some(val.to_owned());
        } else if h.name.eq_ignore_ascii_case(IPC_TOKEN_HEADER)
            && relay_token.replace(val.to_owned()).is_some()
        {
            duplicate_security_header = true;
        }
    }
    if content_length > MAX_HTTP_REQ_BYTES {
        return Err(HostError::Ipc("HTTP body too large".into()));
    }

    let mut body = buf[hdr_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(HostError::Ipc("unexpected EOF while reading HTTP body".into()));
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        query,
        host,
        origin,
        sec_fetch_site,
        content_type,
        relay_token,
        upgrade,
        sec_websocket_key,
        duplicate_security_header,
        body,
    }))
}

fn format_http_response_headers(
    status_code: u16,
    reason: &str,
    content_type: &str,
    body_len: usize,
) -> String {
    format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {body_len}\r\nCache-Control: no-store\r\nContent-Security-Policy: {IPC_CSP_HEADER}\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n"
    )
}

async fn write_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), HostError> {
    let head = format_http_response_headers(status_code, reason, content_type, body.len());
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_json(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    value: &serde_json::Value,
) -> Result<(), HostError> {
    let body = serde_json::to_vec(value)
        .map_err(|e| HostError::Ipc(format!("failed to serialize JSON: {e}")))?;
    write_response(stream, status_code, reason, "application/json", &body).await
}

fn render_ascii_qr(data: &str) -> String {
    match QrCode::new(data.as_bytes()) {
        Ok(code) => code
            .render::<char>()
            .quiet_zone(false)
            .module_dimensions(2, 1)
            .build(),
        Err(_) => String::new(),
    }
}

const LEGACY_ELEVATED_TASK_MSG: &str = "检测到旧版管理员开机任务，当前免提权模式无法直接移除；如不再需要，请在管理员终端执行一次：schtasks /Delete /TN RelayDesktopHost /F";

async fn handle_http_conn(
    mut stream: TcpStream,
    bound_addr: SocketAddr,
    state: Arc<HostIpcState>,
    ctx: Arc<IpcServerContext>,
) -> Result<(), HostError> {
    let req = match tokio::time::timeout(HTTP_READ_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(err)) => {
            let _ = write_json(
                &mut stream,
                400,
                "Bad Request",
                &json!({"ok": false, "error": err.to_string()}),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            let _ = write_json(
                &mut stream,
                408,
                "Request Timeout",
                &json!({"ok": false, "error": "HTTP request timeout"}),
            )
            .await;
            return Ok(());
        }
    };

    // SEC-03: Strict Host, Origin, Sec-Fetch-Site, Content-Type, and X-Relay-Token guards.
    if req.duplicate_security_header {
        return write_json(
            &mut stream,
            400,
            "Bad Request",
            &json!({"ok": false, "error": "duplicate security header"}),
        )
        .await;
    }
    let port = bound_addr.port();
    if !validate_loopback_host(req.host.as_deref(), port) {
        return write_json(
            &mut stream,
            403,
            "Forbidden",
            &json!({"ok": false, "error": "forbidden Host header"}),
        )
        .await;
    }
    if !validate_origin_and_fetch_site(
        req.origin.as_deref(),
        req.sec_fetch_site.as_deref(),
        port,
    ) {
        return write_json(
            &mut stream,
            403,
            "Forbidden",
            &json!({"ok": false, "error": "forbidden cross-site origin"}),
        )
        .await;
    }
    if req.method.eq_ignore_ascii_case("POST")
        && !validate_json_content_type(req.content_type.as_deref())
    {
        return write_json(
            &mut stream,
            415,
            "Unsupported Media Type",
            &json!({"ok": false, "error": "Content-Type must be application/json"}),
        )
        .await;
    }
    if req.method == "GET" && req.path == "/ws/viewer" {
        let query_str = req.query.as_deref().unwrap_or("");
        let params = crate::viewer::parse_query_params(query_str);
        let q_ticket = params.get("ticket").map(String::as_str);
        let ticket_ok = ctx
            .ws_tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .consume(q_ticket, Instant::now());
        if !state.allow_empty_token_for_test && !ticket_ok {
            return write_json(
                &mut stream,
                401,
                "Unauthorized",
                &json!({"ok": false, "error": "missing, expired, or invalid viewer ticket"}),
            )
            .await;
        }
        let is_ws = req
            .upgrade
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let Some(ws_key) = req.sec_websocket_key.as_deref().filter(|k| !k.is_empty()) else {
            return write_json(
                &mut stream,
                400,
                "Bad Request",
                &json!({"ok": false, "error": "missing Sec-WebSocket-Key"}),
            )
            .await;
        };
        if !is_ws {
            return write_json(
                &mut stream,
                400,
                "Bad Request",
                &json!({"ok": false, "error": "expected WebSocket upgrade"}),
            )
            .await;
        }
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(ws_key.as_bytes());
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            stream,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            Some(build_viewer_ws_config()),
        )
        .await;
        crate::viewer::handle_viewer_websocket(ws, query_str, state).await;
        return Ok(());
    }

    if (req.path.starts_with("/host/")
        || req.path == "/host"
        || req.path.starts_with("/viewer/")
        || req.path == "/viewer")
        && !verify_relay_token(req.relay_token.as_deref(), state.ipc_token())
    {
        return write_json(
            &mut stream,
            401,
            "Unauthorized",
            &json!({"ok": false, "error": "missing or invalid X-Relay-Token"}),
        )
        .await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/viewer/ws-ticket") => {
            let ticket = ctx
                .ws_tickets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .issue(Instant::now());
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "ticket": ticket,
                    "expires_in_s": WS_TICKET_TTL.as_secs(),
                }),
            )
            .await
        }
        ("GET", "/") | ("GET", "/app") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                WEBUI_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/health") => write_json(&mut stream, 200, "OK", &json!({"ok": true})).await,
        ("GET", "/host/remote/hosts") => {
            let val = crate::viewer::list_remote_hosts_json(&state).await;
            write_json(&mut stream, 200, "OK", &val).await
        }
        ("GET", "/host/state") => {
            let is_lite = req
                .query
                .as_deref()
                .is_some_and(|q| q.split('&').any(|kv| kv == "lite=1"));
            let snap = if is_lite {
                state.snapshot_lite()
            } else {
                state.snapshot()
            };
            let val = serde_json::to_value(snap)
                .map_err(|e| HostError::Ipc(format!("serialize snapshot failed: {e}")))?;
            write_json(&mut stream, 200, "OK", &val).await
        }
        ("GET", "/host/devices") => {
            let active_id = state
                .host_handle
                .as_ref()
                .and_then(|h| h.active_client_info())
                .map(|(id, _)| id);
            let trusted = if let Some(ref handle) = state.host_handle {
                handle.list_trusted_devices()
            } else {
                state
                    .trust_repo
                    .load_trust_store()?
                    .list()
                    .into_iter()
                    .cloned()
                    .collect()
            };
            let mut devices: Vec<serde_json::Value> = trusted
                .into_iter()
                .map(|d| {
                    let audit = state.device_audit.get(&d.device_id);
                    let online_now = active_id.as_deref() == Some(d.device_id.as_str());
                    json!({
                        "device_id": d.device_id,
                        "device_name": audit.as_ref().map(|a| a.device_name.as_str()).unwrap_or(d.device_name.as_str()),
                        "revoked": d.revoked,
                        "paired_at": d.paired_at,
                        "first_seen_sec": audit.as_ref().map(|a| a.first_seen_sec).unwrap_or(d.paired_at),
                        "last_seen_sec": audit.as_ref().map(|a| a.last_seen_sec).unwrap_or(d.paired_at),
                        "connect_count": audit.as_ref().map(|a| a.connect_count).unwrap_or(0),
                        "online_now": online_now,
                    })
                })
                .collect();
            devices.sort_by(|a, b| {
                let a_on = a["online_now"].as_bool().unwrap_or(false);
                let b_on = b["online_now"].as_bool().unwrap_or(false);
                let a_ts = a["last_seen_sec"].as_u64().unwrap_or(0);
                let b_ts = b["last_seen_sec"].as_u64().unwrap_or(0);
                b_on.cmp(&a_on).then_with(|| b_ts.cmp(&a_ts))
            });
            let now_sec = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let history: Vec<serde_json::Value> = state
                .device_audit
                .list_sessions()
                .into_iter()
                .map(|s| {
                    let live = s.ended_at_sec.is_none();
                    let duration_sec = if live {
                        now_sec.saturating_sub(s.connected_at_sec)
                    } else {
                        s.duration_sec
                    };
                    json!({
                        "id": s.id,
                        "device_id": s.device_id,
                        "device_name": s.device_name,
                        "connected_at_sec": s.connected_at_sec,
                        "ended_at_sec": s.ended_at_sec,
                        "duration_sec": duration_sec,
                        "transport": s.transport,
                        "end_reason": s.end_reason,
                        "live": live,
                    })
                })
                .collect();
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"devices": devices, "history": history}),
            )
            .await
        }
        ("POST", "/host/history/clear") => {
            state.device_audit.clear_sessions();
            write_json(&mut stream, 200, "OK", &json!({"ok": true})).await
        }
        ("POST", "/host/pairing/create") => {
            let mut requested_ttl_s: Option<f64> = None;
            if !req.body.is_empty() {
                let parsed: Result<CreatePairingReq, _> = serde_json::from_slice(&req.body);
                match parsed {
                    Ok(p) => {
                        if let Some(ttl) = p.ttl_s {
                            if !ttl.is_finite() || ttl <= 0.0 {
                                return write_json(
                                    &mut stream,
                                    400,
                                    "Bad Request",
                                    &json!({"ok": false, "error": "ttl_s must be positive"}),
                                )
                                .await;
                            }
                            requested_ttl_s = Some(ttl);
                        }
                    }
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                        )
                        .await;
                    }
                }
            }

            let Some(ref handle) = state.host_handle else {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "host session manager not configured with relay_cfg"}),
                )
                .await;
            };
            let Some(ref relay_cfg) = state.relay_config else {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "relay_cfg not configured"}),
                )
                .await;
            };

            let default_ttl_ms = core_proto::DEFAULT_PAIRING_TTL_MS;
            let ttl_ms = requested_ttl_s
                .map(|s| (s * 1000.0).ceil().clamp(1.0, MAX_PAIRING_TTL_MS as f64) as u64)
                .unwrap_or(default_ttl_ms);
            let actual_now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let anchored_now_ms = if ttl_ms <= default_ttl_ms {
                actual_now_ms.saturating_sub(default_ttl_ms - ttl_ms)
            } else {
                actual_now_ms.saturating_add(ttl_ms - default_ttl_ms)
            };

            match handle.create_pairing_session_at(relay_cfg.clone(), anchored_now_ms) {
                Ok((pair_uri, bundle)) => {
                    let qr_ascii = render_ascii_qr(&pair_uri);
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &json!({
                            "ok": true,
                            "pairing_code": bundle.pairing_code,
                            "pair_uri": pair_uri,
                            "qr_ascii": qr_ascii,
                        }),
                    )
                    .await
                }
                Err(err) => {
                    write_json(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/host/devices/revoke") => {
            let parsed: DeviceIdReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let device_id = parsed.device_id.trim().to_string();
            let revoked = if device_id.is_empty() {
                false
            } else if let Some(ref handle) = state.host_handle {
                handle.revoke_device(&device_id).await?
            } else {
                let mut store = state.trust_repo.load_trust_store()?;
                let changed = store.revoke(&device_id);
                if changed {
                    state.trust_repo.save_trust_store(&store)?;
                }
                changed
            };
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "revoked": revoked,
                    "device_id": device_id,
                }),
            )
            .await
        }
        ("POST", "/host/devices/unrevoke") => {
            let parsed: DeviceIdReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let device_id = parsed.device_id.trim().to_string();
            let unrevoked = if device_id.is_empty() {
                false
            } else if let Some(ref handle) = state.host_handle {
                handle.unrevoke_device(&device_id)?
            } else {
                let mut store = state.trust_repo.load_trust_store()?;
                let changed = store.unrevoke(&device_id);
                if changed {
                    state.trust_repo.save_trust_store(&store)?;
                }
                changed
            };
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "unrevoked": unrevoked,
                    "device_id": device_id,
                }),
            )
            .await
        }
        ("POST", "/host/devices/remove") => {
            let parsed: DeviceIdReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let device_id = parsed.device_id.trim().to_string();
            let removed = if device_id.is_empty() {
                false
            } else if let Some(ref handle) = state.host_handle {
                handle.remove_device(&device_id).await?
            } else {
                let mut store = state.trust_repo.load_trust_store()?;
                let changed = store.remove(&device_id).is_some();
                if changed {
                    state.trust_repo.save_trust_store(&store)?;
                }
                changed
            };
            if removed {
                state.device_audit.remove(&device_id);
            }
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "removed": removed,
                    "device_id": device_id,
                }),
            )
            .await
        }
        ("POST", "/host/session/kick") => {
            let kicked = if let Some(ref handle) = state.host_handle {
                handle.kick_active_client().await
            } else {
                false
            };
            write_json(&mut stream, 200, "OK", &json!({"ok": true, "kicked": kicked})).await
        }
        ("POST", "/host/config") => {
            let parsed: UpdateConfigReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };

            let _cfg_guard = ctx.config_save_lock.lock().await;
            let mut settings = HostSettings::load(&state.data_dir);
            let mut needs_restart = false;

            if let Some(ref addr_raw) = parsed.relay_addr {
                let addr_trimmed = addr_raw.trim();
                let key_opt = parsed
                    .relay_key_uri
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if addr_trimmed.is_empty() && key_opt.is_none() {
                    if settings.relay_cfg_uri.is_some() {
                        settings.relay_cfg_uri = None;
                        needs_restart = true;
                    }
                } else {
                    let ep_res = if let Some(key_str) = key_opt {
                        parse_relay_key_and_addr_uri_only(key_str, addr_trimmed)
                    } else if let Some(ref existing) = state.relay_config {
                        existing.with_addr(addr_trimmed).map_err(Into::into)
                    } else {
                        Err(crate::error::HostError::Config(
                            "请同时填写认证密钥 (rp-key://v1/...)".into(),
                        ))
                    };
                    let ep = match ep_res {
                        Ok(ep) => ep,
                        Err(err) => {
                            return write_json(
                                &mut stream,
                                400,
                                "Bad Request",
                                &json!({"ok": false, "error": format!("无效的中继域名或密钥: {err}")}),
                            )
                            .await;
                        }
                    };
                    if let Err(err) =
                        validate_endpoint_config(&ep, state.allow_empty_token_for_test)
                    {
                        return write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": format!("中继配置校验未通过: {err}")}),
                        )
                        .await;
                    }
                    let canonical_uri = match ep.to_uri() {
                        Ok(u) => u,
                        Err(err) => {
                            return write_json(
                                &mut stream,
                                400,
                                "Bad Request",
                                &json!({"ok": false, "error": format!("中继配置序列化失败: {err}")}),
                            )
                            .await;
                        }
                    };
                    if settings.relay_cfg_uri.as_deref() != Some(canonical_uri.as_str()) {
                        settings.relay_cfg_uri = Some(canonical_uri);
                        needs_restart = true;
                    }
                }
            } else if let Some(ref uri_raw) = parsed.relay_cfg_uri {
                let trimmed = uri_raw.trim();
                if trimmed.is_empty() {
                    if settings.relay_cfg_uri.is_some() {
                        settings.relay_cfg_uri = None;
                        needs_restart = true;
                    }
                } else {
                    // WIN-04: Accept only allowed URI schemes (never local filesystem paths)
                    // and validate with full endpoint policy before persisting canonical URI.
                    let ep = match parse_relay_endpoint_uri_only(trimmed) {
                        Ok(ep) => ep,
                        Err(err) => {
                            return write_json(
                                &mut stream,
                                400,
                                "Bad Request",
                                &json!({"ok": false, "error": format!("无效的 VPS 接入码: {err}")}),
                            )
                            .await;
                        }
                    };
                    if let Err(err) =
                        validate_endpoint_config(&ep, state.allow_empty_token_for_test)
                    {
                        return write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": format!("VPS 接入码校验未通过: {err}")}),
                        )
                        .await;
                    }
                    let canonical_uri = match ep.to_uri() {
                        Ok(u) => u,
                        Err(err) => {
                            return write_json(
                                &mut stream,
                                400,
                                "Bad Request",
                                &json!({"ok": false, "error": format!("VPS 接入码序列化失败: {err}")}),
                            )
                            .await;
                        }
                    };
                    if settings.relay_cfg_uri.as_deref() != Some(canonical_uri.as_str()) {
                        settings.relay_cfg_uri = Some(canonical_uri);
                        needs_restart = true;
                    }
                }
            }

            if let Some(fm) = parsed.fec_mode {
                if settings.fec_mode != fm {
                    settings.fec_mode = fm;
                    *state.fec_mode.write().unwrap_or_else(|e| e.into_inner()) = fm;
                    needs_restart = true;
                }
            }

            if let Some(ref mode_raw) = parsed.relay_transport_mode {
                let normalized = if mode_raw.trim().eq_ignore_ascii_case("udp") {
                    "udp".to_owned()
                } else {
                    "auto".to_owned()
                };
                if settings.relay_transport_mode != normalized {
                    settings.relay_transport_mode = normalized.clone();
                    *state
                        .relay_transport_mode
                        .write()
                        .unwrap_or_else(|e| e.into_inner()) = normalized;
                    needs_restart = true;
                }
            }

            if let Some(ref name_raw) = parsed.host_name {
                let clean: String = name_raw.trim().chars().take(64).collect();
                if !clean.is_empty() {
                    settings.host_name = clean.clone();
                    *state.host_name.write().unwrap_or_else(|e| e.into_inner()) = clean.clone();
                    state.announce_status_tx.send_modify(|st| {
                        st.host_name = clean;
                    });
                }
            }

            if let Some(fps) = parsed.fps {
                let clamped = fps.clamp(15, 120);
                settings.fps = clamped;
                let cur = state.display_mgr.current();
                if cur.fps != clamped {
                    let cfg = DisplayConfig {
                        target_width: cur.target_width,
                        target_height: cur.target_height,
                        fps: clamped,
                        privacy_screen: cur.privacy_screen,
                        virtual_display: cur.virtual_display,
                    };
                    if let Ok(next) = state.display_mgr.apply_config(cfg) {
                        state
                            .flow
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .set_ceiling_fps(next.fps, true);
                        state.media_epoch.fetch_add(1, Ordering::AcqRel);
                        state.need_video_config_flag.store(true, Ordering::Release);
                        let cur_mon = state.active_monitor_index.load(Ordering::Acquire);
                        let prev_target = *state.capture_reconfigure_tx.borrow();
                        let _ = state.capture_reconfigure_tx.send(CaptureTarget {
                            width: prev_target.width,
                            height: prev_target.height,
                            fps: next.fps,
                            monitor_index: cur_mon,
                            scale_to_target: prev_target.scale_to_target,
                        });
                        state.announce_status_tx.send_modify(|st| {
                            st.fps = next.fps;
                        });
                        state.force_idr_flag.store(true, Ordering::Release);
                    }
                }
            }

            if let Some(allow_vps) = parsed.allow_vps_key_connect {
                if settings.allow_vps_key_connect != allow_vps {
                    settings.allow_vps_key_connect = allow_vps;
                    state.allow_vps_key_connect.store(allow_vps, Ordering::Release);
                    needs_restart = true;
                }
            }

            if let Some(lan) = parsed.lan_probe {
                let cur_lan = state.lan_probe.load(Ordering::Acquire);
                if settings.lan_probe != lan || cur_lan != lan {
                    settings.lan_probe = lan;
                    state.lan_probe.store(lan, Ordering::Release);
                    if let Some(ref handle) = state.host_handle {
                        let _ = handle.session().set_p2p_enabled(lan).await;
                        if lan && !state.lan_listener_bound {
                            needs_restart = true;
                        }
                    } else {
                        needs_restart = true;
                    }
                }
            }

            if let Err(err) = settings.save(&state.data_dir) {
                return write_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({"ok": false, "error": err.to_string()}),
                )
                .await;
            }
            drop(_cfg_guard);

            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "restarting": needs_restart}),
            )
            .await?;

            if needs_restart {
                state.restart_notify.notify_one();
            }
            Ok(())
        }
        ("POST", "/host/autostart") => {
            let parsed: UpdateAutostartReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let _ = parsed.minimized;
            if parsed.enabled && parsed.elevated {
                if is_process_elevated() {
                    let res = tokio::task::spawn_blocking(autostart::enable_elevated_task)
                        .await
                        .unwrap_or_else(|e| Err(format!("autostart worker failed: {e}")));
                    match res {
                        Ok(status) => {
                            write_json(
                                &mut stream,
                                200,
                                "OK",
                                &json!({"ok": true, "elevating": false, "autostart": status}),
                            )
                            .await
                        }
                        Err(err) => {
                            write_json(
                                &mut stream,
                                400,
                                "Bad Request",
                                &json!({"ok": false, "error": err}),
                            )
                            .await
                        }
                    }
                } else {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": "当前版本采用免提权标准运行，请使用普通开机自启动"}),
                    )
                    .await
                }
            } else if parsed.enabled {
                let res = tokio::task::spawn_blocking(autostart::enable_user_run)
                    .await
                    .unwrap_or_else(|e| Err(format!("autostart worker failed: {e}")));
                match res {
                    Ok(status) => {
                        write_json(
                            &mut stream,
                            200,
                            "OK",
                            &json!({"ok": true, "elevating": false, "autostart": status}),
                        )
                        .await
                    }
                    Err(err) if err == "needs_elevation_to_remove_task" => {
                        write_json(
                            &mut stream,
                            409,
                            "Conflict",
                            &json!({
                                "ok": false,
                                "code": "legacy_elevated_task",
                                "error": LEGACY_ELEVATED_TASK_MSG,
                            }),
                        )
                        .await
                    }
                    Err(err) => {
                        write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": err}),
                        )
                        .await
                    }
                }
            } else {
                let res = tokio::task::spawn_blocking(autostart::disable_all)
                    .await
                    .unwrap_or_else(|e| Err(format!("autostart worker failed: {e}")));
                match res {
                    Ok(status) => {
                        write_json(
                            &mut stream,
                            200,
                            "OK",
                            &json!({"ok": true, "elevating": false, "autostart": status}),
                        )
                        .await
                    }
                    Err(err) if err == "needs_elevation_to_remove_task" => {
                        write_json(
                            &mut stream,
                            409,
                            "Conflict",
                            &json!({
                                "ok": false,
                                "code": "legacy_elevated_task",
                                "error": LEGACY_ELEVATED_TASK_MSG,
                            }),
                        )
                        .await
                    }
                    Err(err) => {
                        write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": err}),
                        )
                        .await
                    }
                }
            }
        }
        ("POST", "/host/service/install") => {
            let res = tokio::task::spawn_blocking(system_ops::prompt_install_service)
                .await
                .unwrap_or_else(|e| Err(format!("service install failed: {e}")));
            system_ops::invalidate_service_status_cache();
            match res {
                Ok(()) => {
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &json!({"ok": true, "prompted": true}),
                    )
                    .await
                }
                Err(err) => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err}),
                    )
                    .await
                }
            }
        }
        ("POST", "/host/service/uninstall") => {
            let res = tokio::task::spawn_blocking(system_ops::prompt_uninstall_service)
                .await
                .unwrap_or_else(|e| Err(format!("service uninstall failed: {e}")));
            system_ops::invalidate_service_status_cache();
            match res {
                Ok(()) => {
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &json!({"ok": true, "prompted": true}),
                    )
                    .await
                }
                Err(err) => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err}),
                    )
                    .await
                }
            }
        }
        ("POST", "/host/relaunch-elevated") => {
            if is_process_elevated() {
                write_json(
                    &mut stream,
                    200,
                    "OK",
                    &json!({"ok": true, "already_elevated": true}),
                )
                .await
            } else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "当前版本默认免提权运行，不再主动发起 UAC 提权"}),
                )
                .await
            }
        }
        ("POST", "/host/show") => {
            state.show_notify.notify_one();
            write_json(&mut stream, 200, "OK", &json!({"ok": true})).await
        }
        ("POST", "/host/shutdown") => {
            write_json(&mut stream, 200, "OK", &json!({"ok": true, "exiting": true})).await?;
            state.exit_notify.notify_one();
            Ok(())
        }
        ("POST", "/host/ui/register") => {
            if !req.body.is_empty() {
                if let Err(err) = serde_json::from_slice::<RegisterUiReq>(&req.body) {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            }
            // SEC-03: Never accept arbitrary caller-supplied PIDs for future taskkill execution.
            *state.tray_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
            state.ui_shell_alive.store(true, Ordering::Release);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "ui_shell_alive": true}),
            )
            .await
        }
        ("POST", "/host/ui/kill") => {
            if !req.body.is_empty() && serde_json::from_slice::<serde_json::Value>(&req.body).is_err() {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "invalid JSON"}),
                )
                .await;
            }
            // SEC-03: Only clear logical UI shell state; NEVER execute taskkill on arbitrary PIDs.
            let _ = state.tray_pid.lock().unwrap_or_else(|e| e.into_inner()).take();
            state.ui_shell_alive.store(false, Ordering::Release);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "ui_shell_alive": false}),
            )
            .await
        }
        ("POST", "/host/display") => {
            let req_body: UpdateDisplayReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let has_display_fields = req_body.target_width.is_some()
                || req_body.target_height.is_some()
                || req_body.fps.is_some()
                || req_body.privacy_screen.is_some()
                || req_body.virtual_display.is_some();
            if let Some(mon_idx) = req_body.monitor_index {
                if let Err(err) = state.switch_monitor(mon_idx) {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await;
                }
            }
            let cur = state.display_mgr.current();
            let next = if has_display_fields || req_body.monitor_index.is_none() {
                let cfg = DisplayConfig {
                    target_width: req_body.target_width.unwrap_or(cur.target_width),
                    target_height: req_body.target_height.unwrap_or(cur.target_height),
                    fps: req_body.fps.unwrap_or(cur.fps),
                    privacy_screen: req_body.privacy_screen.unwrap_or(cur.privacy_screen),
                    virtual_display: req_body.virtual_display.unwrap_or(cur.virtual_display),
                };
                match state.display_mgr.apply_config(cfg) {
                    Ok(s) => s,
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": err.to_string()}),
                        )
                        .await;
                    }
                }
            } else {
                cur
            };
            let prev_target = *state.capture_reconfigure_tx.borrow();
            let follow_native = req_body.target_width == Some(0)
                && req_body.target_height == Some(0)
                && !next.virtual_display;
            if next.target_width != cur.target_width
                || next.target_height != cur.target_height
                || next.fps != cur.fps
                || next.virtual_display != cur.virtual_display
                || (follow_native && prev_target.scale_to_target)
            {
                let cur_mon = state.active_monitor_index.load(Ordering::Acquire);
                let explicit_dims = !follow_native
                    && ((req_body.target_width.is_some_and(|w| w > 0)
                        || req_body.target_height.is_some_and(|h| h > 0))
                        || next.virtual_display);
                let (w, h, scale_to_target) = if follow_native {
                    let mon_dims = state
                        .current_monitor_list()
                        .monitors
                        .into_iter()
                        .find(|m| m.index == cur_mon)
                        .map(|m| (m.width, m.height))
                        .unwrap_or((next.target_width, next.target_height));
                    (mon_dims.0, mon_dims.1, false)
                } else if explicit_dims {
                    (next.target_width, next.target_height, true)
                } else {
                    (prev_target.width, prev_target.height, prev_target.scale_to_target)
                };
                {
                    let mut f = state.flow.lock().unwrap_or_else(|e| e.into_inner());
                    if next.fps != cur.fps {
                        f.set_ceiling_fps(next.fps, true);
                    }
                    f.on_media_reconfigure();
                }
                state.media_epoch.fetch_add(1, Ordering::AcqRel);
                state.need_video_config_flag.store(true, Ordering::Release);
                let _ = state.capture_reconfigure_tx.send(CaptureTarget {
                    width: w,
                    height: h,
                    fps: next.fps,
                    monitor_index: cur_mon,
                    scale_to_target,
                });
                state.announce_status_tx.send_modify(|st| {
                    st.width = w;
                    st.height = h;
                    st.fps = next.fps;
                });
                state.force_idr_flag.store(true, Ordering::Release);
            }
            let mon_list = state.current_monitor_list();
            let dc_val = serde_json::to_value(next)
                .map_err(|e| HostError::Ipc(format!("serialize display_config failed: {e}")))?;
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "display_config": dc_val,
                    "monitors": mon_list.monitors,
                    "active_monitor_index": mon_list.active_index,
                }),
            )
            .await
        }
        ("GET", "/host/relay/geo-policy") => {
            let Some(ref endpoint) = state.relay_config else {
                return write_json(&mut stream, 200, "OK", &geo_policy_unconfigured_json()).await;
            };
            match fetch_relay_geo_policy(endpoint, RELAY_GEO_POLICY_TIMEOUT).await {
                Ok(st) => write_json(&mut stream, 200, "OK", &geo_policy_status_json(&st)).await,
                Err(err) => {
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &geo_policy_error_json(&err.to_string(), true),
                    )
                    .await
                }
            }
        }
        ("POST", "/host/relay/geo-policy") => {
            let mode = match parse_geo_policy_mode_req(&req.body) {
                Ok(m) => m,
                Err(msg) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": msg}),
                    )
                    .await;
                }
            };
            let Some(ref endpoint) = state.relay_config else {
                return write_json(&mut stream, 200, "OK", &geo_policy_unconfigured_json()).await;
            };
            match set_relay_geo_policy(endpoint, mode, RELAY_GEO_POLICY_TIMEOUT).await {
                Ok(st) => write_json(&mut stream, 200, "OK", &geo_policy_status_json(&st)).await,
                Err(err) => {
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &geo_policy_error_json(&err.to_string(), false),
                    )
                    .await
                }
            }
        }
        ("POST", "/host/capture") => {
            let parsed: UpdateCaptureReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            state
                .static_capture
                .store(parsed.static_mode, Ordering::Release);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "static_mode": parsed.static_mode}),
            )
            .await
        }
        _ => {
            write_json(
                &mut stream,
                404,
                "Not Found",
                &json!({"ok": false, "error": format!("unknown route {} {}", req.method, req.path)}),
            )
            .await
        }
    }
}

const WEBUI_HTML: &str = include_str!("webui.html");

#[cfg(test)]
mod tests {
    use core_client::VpsRegion;

    use super::*;

    #[test]
    fn parse_geo_policy_mode_req_accepts_valid_and_rejects_invalid() {
        assert_eq!(
            parse_geo_policy_mode_req(br#"{"mode":"auto"}"#).unwrap(),
            GeoPolicyMode::Auto
        );
        assert_eq!(
            parse_geo_policy_mode_req(br#"{"mode":"block_cn"}"#).unwrap(),
            GeoPolicyMode::BlockCn
        );
        assert_eq!(
            parse_geo_policy_mode_req(br#"{"mode":"block_non_cn"}"#).unwrap(),
            GeoPolicyMode::BlockNonCn
        );
        assert_eq!(
            parse_geo_policy_mode_req(br#"{"mode":"allow_all"}"#).unwrap(),
            GeoPolicyMode::AllowAll
        );

        assert!(parse_geo_policy_mode_req(br#"{"mode":"unknown"}"#).is_err());
        assert!(parse_geo_policy_mode_req(br#"{"mode":""}"#).is_err());
        assert!(parse_geo_policy_mode_req(br#"{}"#).is_err());
        assert!(parse_geo_policy_mode_req(br#"{bad_json"#).is_err());
    }

    #[test]
    fn geo_policy_json_builders_emit_expected_schema() {
        let st = RelayGeoPolicyStatus {
            configured: GeoPolicyMode::Auto,
            effective: GeoPolicyMode::BlockCn,
            vps_region: VpsRegion::Overseas,
            blocked_count: 17,
            cn_v4_ranges: 8421,
            cn_v6_ranges: 3210,
        };
        let v = geo_policy_status_json(&st);
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["supported"], json!(true));
        assert_eq!(v["configured"], json!("auto"));
        assert_eq!(v["effective"], json!("block_cn"));
        assert_eq!(v["vps_region"], json!("overseas"));
        assert_eq!(v["blocked_count"], json!(17));
        assert_eq!(v["cn_v4_ranges"], json!(8421));
        assert_eq!(v["cn_v6_ranges"], json!(3210));

        let uncfg = geo_policy_unconfigured_json();
        assert_eq!(uncfg["ok"], json!(false));
        assert_eq!(uncfg["supported"], json!(false));
        assert_eq!(uncfg["error"], json!("尚未配置个人 VPS 中继"));

        let old_relay = geo_policy_error_json("unknown action: set_geo_policy", false);
        assert_eq!(old_relay["ok"], json!(false));
        assert_eq!(old_relay["supported"], json!(false));

        let transient = geo_policy_error_json("connection timed out", false);
        assert_eq!(transient["ok"], json!(false));
        assert_eq!(transient["supported"], json!(true));
    }

    #[test]
    fn parse_relay_uri_only_rejects_local_file_paths_and_accepts_valid_schemes() {
        let ep = RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
            quic_addr: Some("127.0.0.1:8444".into()),
            relay_token: "test-token".into(),
            tls_sha256: Some([0x22; 32]),
            allow_insecure_local: false,
            noise_pub: None,
        };
        let cfg_uri = ep.to_uri().unwrap();
        assert_eq!(parse_relay_endpoint_uri_only(&cfg_uri).unwrap(), ep);

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("relay.uri");
        std::fs::write(&file_path, format!("{cfg_uri}\n")).unwrap();
        assert!(parse_relay_endpoint_uri_only(file_path.to_str().unwrap()).is_err());
        assert!(parse_relay_key_and_addr_uri_only(file_path.to_str().unwrap(), "127.0.0.1:9444").is_err());
        assert!(parse_relay_endpoint_uri_only("/etc/passwd").is_err());

        let udp_ep = RelayEndpointConfig {
            wss_url: "udp://127.0.0.1:9444".into(),
            quic_addr: Some("127.0.0.1:9444".into()),
            relay_token: hex::encode([0x44u8; 32]),
            tls_sha256: None,
            allow_insecure_local: false,
            noise_pub: Some([0x33; 32]),
        };
        let udp_key_uri = udp_ep.to_key_uri().unwrap();
        assert!(parse_relay_endpoint_uri_only(&udp_key_uri).is_err());
        let udp_uri = udp_ep.to_uri().unwrap();
        assert!(udp_uri.starts_with(core_proto::RELAY_UDP_URI_PREFIX));
        assert_eq!(parse_relay_endpoint_uri_only(&udp_uri).unwrap(), udp_ep);
        assert_eq!(
            parse_relay_key_and_addr_uri_only(&udp_key_uri, "127.0.0.1:9444").unwrap(),
            udp_ep
        );
    }

    #[test]
    fn format_http_response_headers_includes_security_headers() {
        let head = format_http_response_headers(200, "OK", "text/html; charset=utf-8", 42);
        assert!(head.contains("Content-Security-Policy: "));
        assert!(head.contains("frame-ancestors 'none'"));
        assert!(head.contains("object-src 'none'"));
        assert!(head.contains("base-uri 'none'"));
        assert!(head.contains("connect-src 'self' ws://127.0.0.1:* ws://localhost:*"));
        assert!(head.contains("X-Frame-Options: DENY\r\n"));
        assert!(head.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(head.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(head.contains("Content-Length: 42\r\n"));
    }

    #[test]
    fn ws_ticket_store_enforces_single_use_and_expiry() {
        let mut store = WsTicketStore::new(Duration::from_secs(30), 2);
        let t0 = Instant::now();
        let tok1 = store.issue(t0);
        let tok2 = store.issue(t0 + Duration::from_secs(1));
        assert_eq!(tok1.len(), 64);
        assert!(store.consume(Some(&tok1), t0 + Duration::from_secs(5)));
        // Single-use: second attempt fails.
        assert!(!store.consume(Some(&tok1), t0 + Duration::from_secs(5)));
        // Wrong ticket fails.
        assert!(!store.consume(Some("deadbeef"), t0 + Duration::from_secs(5)));
        // Expired ticket fails.
        assert!(!store.consume(Some(&tok2), t0 + Duration::from_secs(32)));

        // Capacity eviction drops oldest entry.
        let a = store.issue(t0);
        let b = store.issue(t0 + Duration::from_secs(2));
        let c = store.issue(t0 + Duration::from_secs(3));
        assert!(!store.consume(Some(&a), t0 + Duration::from_secs(4)));
        assert!(store.consume(Some(&b), t0 + Duration::from_secs(4)));
        assert!(store.consume(Some(&c), t0 + Duration::from_secs(4)));
    }

    #[test]
    fn viewer_ws_config_has_bounded_limits() {
        let cfg = build_viewer_ws_config();
        assert_eq!(cfg.max_message_size, Some(128 * 1024));
        assert_eq!(cfg.max_frame_size, Some(128 * 1024));
        assert_eq!(cfg.max_write_buffer_size, 4 * 1024 * 1024);
    }
}
